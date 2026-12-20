//! A lease binds the existing desktop session to its Windows token.
use crate::{attachment::Attachment, session_server::SessionServerContext};
use anyhow::{Context, ensure};
use gpapi::service::transport::ipc;
use gpapi::{
  service::transport::WINDOWS_ADMISSION_REQUEST,
  windows::{PipeClientIdentity, create_service_admission_pipe},
};
use std::{sync::Arc, time::Duration};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::windows::named_pipe::NamedPipeServer,
  task::JoinSet,
};
use tokio_util::sync::CancellationToken;

pub(super) struct Admission {
  listener: NamedPipeServer,
  ctx: Arc<SessionServerContext>,
}
struct Lease {
  ctx: Arc<SessionServerContext>,
  session: uuid::Uuid,
}
impl Drop for Lease {
  fn drop(&mut self) {
    self.ctx.registry().revoke(self.session);
  }
}
impl Admission {
  pub fn new(ctx: Arc<SessionServerContext>) -> anyhow::Result<Self> {
    Ok(Self {
      listener: create_service_admission_pipe(true)?,
      ctx,
    })
  }
  pub async fn run(mut self, cancel: CancellationToken) -> anyhow::Result<()> {
    let mut clients = JoinSet::new();
    let result = loop {
      tokio::select! {
        _ = cancel.cancelled() => break Ok(()),
        result = self.listener.connect() => {
          if let Err(error) = result { break Err(error.into()); }
          let next = match create_service_admission_pipe(false) { Ok(next) => next, Err(error) => break Err(error.into()) };
          let pipe = std::mem::replace(&mut self.listener, next);
          let ctx = self.ctx.clone();
          let cancel = cancel.clone();
          clients.spawn(async move {
            if let Err(error) = serve(pipe, ctx, cancel).await { log::warn!("Desktop lease ended: {error:#}"); }
          });
        }
        _ = clients.join_next(), if !clients.is_empty() => {},
      }
    };
    // Drop each lease before the shared session registry and service runtime disappear.
    clients.abort_all();
    while clients.join_next().await.is_some() {}
    result
  }
}
async fn serve(
  mut pipe: NamedPipeServer,
  ctx: Arc<SessionServerContext>,
  cancel: CancellationToken,
) -> anyhow::Result<()> {
  let mut request = [0; WINDOWS_ADMISSION_REQUEST.len()];
  tokio::select! {
    _ = cancel.cancelled() => return Ok(()),
    result = tokio::time::timeout(Duration::from_secs(10), pipe.read_exact(&mut request)) => { result.context("Desktop admission timed out")??; }
  }
  ensure!(
    request == WINDOWS_ADMISSION_REQUEST,
    "Invalid desktop admission request"
  );
  // This synchronous call impersonates, duplicates and reverts before any await.
  let identity = Arc::new(PipeClientIdentity::from_pipe(&pipe)?);
  let process = gpapi::windows::AdmittedProcess::capture(&pipe)?;
  let info = ctx
    .registry()
    .issue_windows(env!("CARGO_PKG_VERSION"), identity.clone())?;
  let _lease = Lease {
    ctx: ctx.clone(),
    session: info.session_id,
  };
  let data = serde_json::to_vec(&*info)?;
  pipe.write_u32(data.len() as u32).await?;
  pipe.write_all(&data).await?;
  let mut byte = [0];
  loop {
    tokio::select! {
      _ = cancel.cancelled() => return Ok(()),
      result = pipe.read(&mut byte) => if result? == 0 { return Ok(()) },
    }
    ensure!(byte == [1], "Invalid attachment request");
    let id = uuid::Uuid::new_v4();
    let mut data = identity.create_control_pipe(&ipc::windows::pipe_name(id))?;
    pipe.write_all(id.as_bytes()).await?;
    let accept = async {
      data.connect().await?;
      data.read_exact(&mut request).await?;
      ensure!(request == WINDOWS_ADMISSION_REQUEST, "Invalid desktop request");
      process.verify(&data, &identity)?;
      anyhow::Ok(())
    };
    tokio::select! {
      _ = cancel.cancelled() => return Ok(()),
      result = pipe.read(&mut byte) => {
        ensure!(result? == 0, "Premature attachment request");
        return Ok(())
      }
      result = tokio::time::timeout(Duration::from_secs(5), accept) => match result {
        Ok(Ok(())) => {
          tokio::spawn(Attachment::accept_ipc(ipc::Channel::new(data), info.session_id, ctx.clone()));
        }
        _ => log::warn!("Rejected unverified desktop attachment"),
      }
    }
  }
}
