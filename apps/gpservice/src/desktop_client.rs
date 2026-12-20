use anyhow::{Context, ensure};
use std::sync::{
  Arc,
  atomic::{AtomicBool, Ordering},
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::UnixStream,
};
use tokio_util::sync::CancellationToken;

use crate::{attachment::Attachment, session_server::SessionServerContext};
use gpapi::service::transport::{
  DESKTOP_GUI_EXITED, DESKTOP_GUI_INSTALLER, DESKTOP_RENDERING_RETRY, DESKTOP_SWITCH_BEGIN, DESKTOP_SWITCH_CANCEL,
  DESKTOP_SWITCH_COMMIT,
  ipc::{SessionInfo, unix},
};

pub(crate) async fn attachments(
  mut control: UnixStream,
  ctx: Arc<SessionServerContext>,
  info: Arc<SessionInfo>,
) -> anyhow::Result<()> {
  unix::publish(&mut control, &info).await?;
  while let Some(channel) = unix::accept(&mut control).await? {
    tokio::spawn(Attachment::accept_ipc(channel, info.session_id, ctx.clone()));
  }
  Ok(())
}
// The supervisor owns this channel. Each sequential child receives only an
// attachment channel and cannot commit a switch or renew the session.
async fn launch_channel(
  channel: &mut UnixStream,
  ctx: Arc<SessionServerContext>,
  uid: u32,
) -> anyhow::Result<(uuid::Uuid, tokio_util::sync::DropGuard)> {
  channel.write_u8(1).await?;
  let mut factory = unix::grant(channel).await?;
  let info = ctx.registry().issue(ctx.product_version(), Some(uid))?;
  let id = info.session_id;
  let stop = CancellationToken::new();
  let guard = stop.clone().drop_guard();
  tokio::spawn(async move {
    let run = async {
      factory.write_u8(ctx.product_version().len().try_into()?).await?;
      factory.write_all(ctx.product_version().as_bytes()).await?;
      while let Some(child) = unix::next_stream(&mut factory).await? {
        if let Err(err) = attachments(child, ctx.clone(), info.clone()).await {
          log::warn!("Desktop child disconnected: {err}");
        }
      }
      anyhow::Ok(())
    };
    tokio::select! {
      _ = stop.cancelled() => {},
      result = run => if let Err(err)=result { log::warn!("Desktop channel ended: {err}") }
    }
  });
  Ok((id, guard))
}

pub(crate) async fn serve(
  mut channel: UnixStream,
  ctx: Arc<SessionServerContext>,
  uid: u32,
  restart: Arc<AtomicBool>,
  cancel: CancellationToken,
) -> anyhow::Result<()> {
  let mut rendering_renewed = false;
  loop {
    let registry = ctx.registry();
    let mut active = launch_channel(&mut channel, ctx.clone(), uid).await?;
    let mut pending = None;
    let result = tokio::select! {
      _ = cancel.cancelled() => Ok(None),
      result = async {
        loop {
          match read_control(&mut channel).await? {
            Some(DESKTOP_GUI_INSTALLER) => {
              channel.write_all(&[u8::from(crate::gui_installation::installer().is_some())]).await?;
            }
            Some(DESKTOP_SWITCH_BEGIN) => {
              ensure!(pending.is_none(), "A GUI switch is already pending");
              pending = Some(launch_channel(&mut channel, ctx.clone(), uid).await?);
            }
            Some(DESKTOP_SWITCH_COMMIT) => {
              let replacement = pending.take().context("No GUI switch is pending")?;
              registry.revoke(active.0);
              active = replacement;
            }
            Some(DESKTOP_SWITCH_CANCEL) => {
              let replacement = pending.take().context("No GUI switch is pending")?;
              registry.revoke(replacement.0);
            }
            message => break Ok(message),
          }
        }
      } => result,
    };
    registry.revoke(active.0);
    if let Some((session_id, _guard)) = pending {
      registry.revoke(session_id);
    }
    let requested = restart.swap(false, Ordering::SeqCst);
    match result? {
      None => return Ok(()),
      Some(DESKTOP_GUI_EXITED) if requested => {}
      Some(DESKTOP_GUI_EXITED) => return Ok(()),
      Some(DESKTOP_RENDERING_RETRY) => {
        ensure!(!rendering_renewed, "Rendering recovery already requested");
        rendering_renewed = true;
      }
      Some(_) => anyhow::bail!("Invalid desktop control message"),
    }
  }
}

async fn read_control(channel: &mut UnixStream) -> anyhow::Result<Option<u8>> {
  let mut byte = [0];
  let n = channel.read(&mut byte).await.context("Desktop control socket failed")?;
  Ok((n != 0).then_some(byte[0]))
}

pub fn listen_activation(ctx: Arc<SessionServerContext>, uid: u32, stop: CancellationToken) -> anyhow::Result<()> {
  use std::os::unix::fs::{FileTypeExt, PermissionsExt};
  let path = common::paths::service_lock_file().with_extension("sock");
  if let Ok(meta) = path.symlink_metadata() {
    ensure!(meta.file_type().is_socket(), "Unexpected activation path");
    std::fs::remove_file(&path)?;
  }
  let listener = tokio::net::UnixListener::bind(&path)?;
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
  tokio::spawn(async move {
    loop {
      let accepted = tokio::select! {
        _ = stop.cancelled() => break,
        result = listener.accept() => result,
      };
      let Ok((mut peer, _)) = accepted else {
        break;
      };
      if !peer.peer_cred().is_ok_and(|c| c.uid() == uid) {
        continue;
      }
      let ctx = ctx.clone();
      tokio::spawn(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
          let action = peer.read_u8().await?;
          let size = peer.read_u16().await? as usize;
          ensure!(size <= 4096 && action <= 1, "Invalid activation");
          let mut bytes = vec![0; size];
          peer.read_exact(&mut bytes).await?;
          if action == 1 {
            ctx.activate_gui(serde_json::from_slice(&bytes)?).await;
          }
          peer.write_u8(1).await?;
          anyhow::Ok(())
        })
        .await;
      });
    }
    let _ = std::fs::remove_file(path);
  });
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{request_dispatcher::RequestDispatcher, session_registry::SessionRegistry, vpn_task::LifecycleHandle};
  use gpapi::service::transport::ServerMessage;
  async fn receive_launch(parent: &mut UnixStream) -> UnixStream {
    assert_eq!(parent.read_u8().await.unwrap(), 1);
    let mut stream = unix::receive(parent).await.unwrap();
    let mut version = vec![0; stream.read_u8().await.unwrap() as usize];
    stream.read_exact(&mut version).await.unwrap();
    assert_eq!(version, env!("CARGO_PKG_VERSION").as_bytes());
    stream
  }
  async fn child(launch: &mut UnixStream) -> (UnixStream, uuid::Uuid) {
    let mut control = unix::request(launch).await.unwrap();
    let info = unix::read_info(&mut control).await.unwrap();
    let mut data = unix::connect(&mut control).await.unwrap();
    data.attach(env!("CARGO_PKG_VERSION")).await.unwrap().unwrap();
    assert!(matches!(
      data.receive::<ServerMessage>().await.unwrap(),
      ServerMessage::Attached { .. }
    ));
    (control, info.session_id)
  }
  #[tokio::test]
  async fn supervised_children_switch_restart_and_shutdown() {
    let registry = Arc::new(SessionRegistry::for_tests(uuid::Uuid::new_v4()));
    let restart = Arc::new(AtomicBool::new(false));
    let dispatcher = Arc::new(RequestDispatcher::new(
      LifecycleHandle::for_tests(),
      restart.clone(),
      Arc::new(gpapi::utils::redact::Redaction::new()),
      true,
      false,
    ));
    let (_, state) = tokio::sync::watch::channel(gpapi::service::vpn_state::VpnState::Disconnected);
    let ctx = Arc::new(SessionServerContext::new(
      env!("CARGO_PKG_VERSION"),
      registry.clone(),
      dispatcher,
      &state,
    ));
    let (mut parent, service) = UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(service, ctx, 1234, restart.clone(), CancellationToken::new()));
    let mut launch = receive_launch(&mut parent).await;
    let (helper, id) = child(&mut launch).await;
    drop(helper);
    let (mut gui, active) = child(&mut launch).await;
    assert_eq!(active, id);
    for command in [DESKTOP_SWITCH_CANCEL, DESKTOP_SWITCH_COMMIT] {
      parent.write_u8(DESKTOP_SWITCH_BEGIN).await.unwrap();
      let mut pending = receive_launch(&mut parent).await;
      let (mut candidate, next) = child(&mut pending).await;
      assert_ne!(active, next);
      parent.write_u8(command).await.unwrap();
      if command == DESKTOP_SWITCH_CANCEL {
        assert_eq!(candidate.read(&mut [0]).await.unwrap(), 0);
        assert!(registry.has_session(active));
        assert!(!registry.has_session(next));
      } else {
        assert_eq!(gui.read(&mut [0]).await.unwrap(), 0);
        assert!(!registry.has_session(active));
        assert!(registry.has_session(next));
      }
    }
    restart.store(true, Ordering::SeqCst);
    parent.write_u8(DESKTOP_GUI_EXITED).await.unwrap();
    let mut launch = receive_launch(&mut parent).await;
    let (_gui, restarted) = child(&mut launch).await;
    parent.write_u8(DESKTOP_RENDERING_RETRY).await.unwrap();
    let mut launch = receive_launch(&mut parent).await;
    let (_gui, renewed) = child(&mut launch).await;
    assert_ne!(restarted, renewed);
    assert!(!registry.has_session(restarted));
    drop(parent);
    task.await.unwrap().unwrap();
    assert!(!registry.has_session(renewed));
  }
}
