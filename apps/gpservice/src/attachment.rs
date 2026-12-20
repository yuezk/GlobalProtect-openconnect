use std::{
  collections::HashSet,
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
  time::Duration,
};

use gpapi::service::transport::ipc;
use gpapi::service::transport::ipc::{Control, Incoming};
use gpapi::service::transport::{
  ClientMessage, CloseReason, HandshakeRejection, ServerMessage, ServerPrelude, ServiceErrorCode, ServiceResult,
};
use gpapi::{hip::HipSource, service::request::ServiceRequest};
use log::info;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
  session_registry::{HandshakePermit, SessionError},
  session_server::SessionServerContext,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const PONG_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTION_QUEUE: usize = 64;
const MAX_PENDING_REQUESTS: usize = 64;

pub(crate) enum ConnectionCommand {
  Send(ServerMessage),
  Reply { id: Uuid, result: ServiceResult },
}

#[derive(Clone)]
pub(crate) struct ConnectionControl {
  connection_id: Uuid,
  tx: mpsc::Sender<ConnectionCommand>,
  close_tx: watch::Sender<Option<CloseReason>>,
  statistics: watch::Sender<Option<gpapi::session::desktop::tunnel::TunnelStatisticsSnapshot>>,
  statistics_enabled: Arc<AtomicBool>,
  committed: Arc<AtomicBool>,
}

impl ConnectionControl {
  pub fn new(connection_id: Uuid, tx: mpsc::Sender<ConnectionCommand>) -> (Self, watch::Receiver<Option<CloseReason>>) {
    let (close_tx, close_rx) = watch::channel(None);
    (
      Self {
        connection_id,
        tx,
        close_tx,
        statistics: watch::channel(None).0,
        statistics_enabled: Arc::new(AtomicBool::new(false)),
        committed: Arc::new(AtomicBool::new(false)),
      },
      close_rx,
    )
  }

  pub fn connection_id(&self) -> Uuid {
    self.connection_id
  }

  pub fn send(&self, command: ConnectionCommand) -> Result<(), ()> {
    self.tx.try_send(command).map_err(|_| ())
  }

  pub fn is_closed(&self) -> bool {
    self.tx.is_closed() || self.close_tx.borrow().is_some()
  }

  pub fn close(&self, reason: CloseReason) {
    self.set_statistics_enabled(false);
    self.close_tx.send_replace(Some(reason));
  }

  pub fn mark_committed(&self) {
    self.committed.store(true, Ordering::Release);
  }

  pub fn is_committed(&self) -> bool {
    self.committed.load(Ordering::Acquire)
  }

  pub fn statistics_enabled(&self) -> bool {
    self.statistics_enabled.load(Ordering::Acquire)
  }

  pub fn set_statistics_enabled(&self, enabled: bool) {
    self.statistics_enabled.store(enabled, Ordering::Release);
    if !enabled {
      self.statistics.send_replace(None);
    }
  }

  pub fn clear_statistics(&self) {
    self.statistics.send_replace(None);
  }

  pub fn publish_statistics(&self, snapshot: gpapi::session::desktop::tunnel::TunnelStatisticsSnapshot) {
    if self.statistics_enabled() && !self.is_closed() {
      self.statistics.send_replace(Some(snapshot));
    }
  }

  pub fn subscribe_statistics(
    &self,
  ) -> watch::Receiver<Option<gpapi::session::desktop::tunnel::TunnelStatisticsSnapshot>> {
    self.statistics.subscribe()
  }

  pub async fn send_reply(&self, id: Uuid, result: ServiceResult) {
    let _ = self.tx.send(ConnectionCommand::Reply { id, result }).await;
  }
}

#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeServer;
struct Transport {
  channel: ipc::Channel<Stream>,
  session: Uuid,
}
impl Transport {
  async fn send(&mut self, message: &ServerMessage) -> anyhow::Result<()> {
    self.channel.send(message).await
  }
  async fn control(&mut self, message: Control) -> anyhow::Result<()> {
    self.channel.send(&message).await
  }
  async fn close(&mut self, reason: CloseReason) {
    let _ = self.control(Control::Close { reason }).await;
  }
  async fn receive(&mut self) -> Result<Incoming<ClientMessage>, CloseReason> {
    self.channel.receive().await.map_err(|_| CloseReason::MalformedMessage)
  }
}
pub(crate) struct Attachment;
impl Attachment {
  pub async fn accept_ipc(channel: ipc::Channel<Stream>, session: Uuid, ctx: Arc<SessionServerContext>) {
    let mut socket = Transport { channel, session };
    let Some(slot) = ctx.try_handshake_slot() else {
      socket.close(CloseReason::InternalError).await;
      return;
    };

    let established = tokio::time::timeout(HANDSHAKE_TIMEOUT, establish(&mut socket, &ctx)).await;
    let (permit, control, mut command_rx, mut close_rx, generation) = match established {
      Ok(Ok(established)) => established,
      Ok(Err(reason)) => {
        socket.close(reason).await;
        return;
      }
      Err(_) => {
        ctx.remove_closed_connections().await;
        socket.close(CloseReason::HandshakeTimeout).await;
        return;
      }
    };
    drop(slot);

    info!("Authenticated GUI connection {}", control.connection_id());
    let mut pending_requests = HashSet::new();
    let mut statistics_rx = control.subscribe_statistics();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(1));
    let mut last_outbound = Instant::now();
    let mut pong_deadline = None;

    loop {
      tokio::select! {
        biased;
        command = command_rx.recv() => {
          let Some(command) = command else { break };
          match command {
            ConnectionCommand::Send(message) => {
              if socket.send(&message).await.is_err() {
                break;
              }
              last_outbound = Instant::now();
            }
            ConnectionCommand::Reply { id, result } => {
              if !pending_requests.remove(&id) {
                socket.close(CloseReason::MalformedMessage).await;
                break;
              }
              let message = ServerMessage::Reply { id, result };
              if socket.send(&message).await.is_err() {
                break;
              }
              last_outbound = Instant::now();
            }
          }
        }
        changed = close_rx.changed() => {
          if changed.is_err() { break; }
          let reason = *close_rx.borrow_and_update();
          if let Some(reason) = reason {
            socket.close(reason).await;
            break;
          }
        }
        frame = socket.receive() => {
          match frame {
            Ok(Incoming::Message(message)) => {
              if handle_client_message(
                message,
                &ctx,
                &control,
                permit.session_id,
                permit.desktop_uid,
                generation,
                &mut pending_requests,
              ).await.is_err() {
                socket.close(CloseReason::MalformedMessage).await;
                break;
              }
            }
            Ok(Incoming::Control(Control::Ping)) => {
              if socket.control(Control::Pong).await.is_err() { break; }
              last_outbound = Instant::now();
            }
            Ok(Incoming::Control(Control::Pong)) => pong_deadline = None,
            Ok(Incoming::Control(Control::Close { .. })) => break,
            Err(reason) => {
              socket.close(reason).await;
              break;
            }
          }
        }
        _ = heartbeat.tick() => {
          let now = Instant::now();
          if pong_deadline.is_some_and(|deadline| now >= deadline) {
            socket.close(CloseReason::HeartbeatTimeout).await;
            break;
          }
          if pong_deadline.is_none() && now.duration_since(last_outbound) >= HEARTBEAT_INTERVAL {
            if socket.control(Control::Ping).await.is_err() { break; }
            last_outbound = now;
            pong_deadline = Some(now + PONG_TIMEOUT);
          }
        }
        changed = statistics_rx.changed() => {
          if changed.is_err() { break; }
          let snapshot = statistics_rx.borrow_and_update().clone();
          if control.statistics_enabled() {
            if let Some(snapshot) = snapshot {
              if socket.send(&ServerMessage::TunnelStatistics { snapshot }).await.is_err() { break; }
              last_outbound = Instant::now();
            }
          }
        }
      }
    }

    ctx
      .remove_connection(control.connection_id(), permit.session_id, generation)
      .await;
    ctx
      .hip_previews
      .cancel_connection(permit.session_id, control.connection_id())
      .await;
    info!("GUI connection {} closed", control.connection_id());
  }
}

async fn establish(
  socket: &mut Transport,
  ctx: &Arc<SessionServerContext>,
) -> Result<
  (
    HandshakePermit,
    ConnectionControl,
    mpsc::Receiver<ConnectionCommand>,
    watch::Receiver<Option<CloseReason>>,
    u64,
  ),
  CloseReason,
> {
  let permit = {
    let Transport { channel, session } = socket;
    let hello: ipc::Hello = channel.receive().await.map_err(|_| CloseReason::MalformedMessage)?;
    if let Err(reason) = hello.check(ctx.product_version()) {
      let _ = channel.send(&ServerPrelude::Rejected(reason)).await;
      return Err(CloseReason::VersionMismatch);
    }
    let permit = match ctx.registry().begin_handshake(*session) {
      Ok(permit) => permit,
      Err(err) => {
        let reason = if matches!(err, SessionError::ReconnectSuperseded) {
          HandshakeRejection::ReconnectSuperseded
        } else {
          HandshakeRejection::Unauthorized
        };
        let _ = channel.send(&ServerPrelude::Rejected(reason)).await;
        return Err(CloseReason::HandshakeFailed);
      }
    };
    channel
      .send(&ServerPrelude::Ready)
      .await
      .map_err(|_| CloseReason::HandshakeFailed)?;
    permit
  };
  if !matches!(socket.receive().await?, Incoming::Message(ClientMessage::Attach { .. })) {
    return Err(CloseReason::MalformedMessage);
  }

  let (tx, mut rx) = mpsc::channel(CONNECTION_QUEUE);
  let (control, close_rx) = ConnectionControl::new(Uuid::new_v4(), tx);
  let prepared = ctx
    .prepare_connection(&permit, control.clone())
    .await
    .map_err(|err| match err {
      SessionError::ReconnectSuperseded => CloseReason::ReconnectSuperseded,
      SessionError::Unauthorized => CloseReason::Unauthorized,
      _ => CloseReason::InternalError,
    })?;

  let Some(ConnectionCommand::Send(attached @ ServerMessage::Attached { .. })) = rx.recv().await else {
    ctx.abandon_connection(control.connection_id()).await;
    return Err(CloseReason::InternalError);
  };
  if socket.send(&attached).await.is_err() {
    ctx.abandon_connection(control.connection_id()).await;
    return Err(CloseReason::InternalError);
  }
  let replaced = ctx
    .commit_connection(&permit, &control)
    .await
    .map_err(|err| match err {
      SessionError::ReconnectSuperseded => CloseReason::ReconnectSuperseded,
      SessionError::Unauthorized => CloseReason::Unauthorized,
      _ => CloseReason::InternalError,
    })?;
  if let Some(replaced) = replaced {
    replaced.close(CloseReason::SessionReplaced);
  }
  Ok((permit, control, rx, close_rx, prepared.generation))
}

async fn handle_client_message(
  message: ClientMessage,
  ctx: &Arc<SessionServerContext>,
  control: &ConnectionControl,
  session_id: Uuid,
  desktop_uid: Option<u32>,
  generation: u64,
  pending_requests: &mut HashSet<Uuid>,
) -> Result<(), ()> {
  match message {
    ClientMessage::Attach { .. } => Err(()),
    ClientMessage::Resync { .. } => ctx.send_snapshot(control).await,
    ClientMessage::Request { id, request } => {
      if pending_requests.len() >= MAX_PENDING_REQUESTS || !pending_requests.insert(id) {
        return Err(());
      }
      if !ctx.registry().is_current(session_id, generation) {
        pending_requests.remove(&id);
        return Err(());
      }

      if let ServiceRequest::SetTunnelStatisticsEnabled { enabled } = request {
        let result = ctx
          .set_statistics_enabled(control, session_id, generation, enabled)
          .await;
        control.send(ConnectionCommand::Reply { id, result }).map_err(|_| ())?;
        return Ok(());
      }

      if let ServiceRequest::SetWindowsPatchInterest { enabled } = &request {
        #[cfg(windows)]
        ctx.patch_checks.set_interest(control.connection_id(), *enabled);
        #[cfg(not(windows))]
        let _ = enabled;
        control
          .send(ConnectionCommand::Reply {
            id,
            result: ServiceResult::Accepted,
          })
          .map_err(|_| ())?;
        return Ok(());
      }
      if let ServiceRequest::RefreshWindowsPatches { after } = &request {
        #[cfg(windows)]
        {
          let checks = ctx.patch_checks.clone();
          let control = control.clone();
          let after = Some(after.unwrap_or(0));
          tokio::spawn(async move {
            let success = checks.refresh(after).await;
            let result = if success {
              ServiceResult::Accepted
            } else {
              ServiceResult::rejected(ServiceErrorCode::Internal, "Couldn’t check local updates.")
            };
            let _ = control.send(ConnectionCommand::Reply { id, result });
          });
        }
        #[cfg(not(windows))]
        {
          let _ = after;
          control
            .send(ConnectionCommand::Reply {
              id,
              result: ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Windows patch checks are unavailable"),
            })
            .map_err(|_| ())?;
        }
        return Ok(());
      }

      if let ServiceRequest::StoreEditedHipReportChunk(report) = request {
        let upload_id = report.upload_id.as_deref().and_then(|id| Uuid::parse_str(id).ok());
        let result = if report.upload_id.is_some() && upload_id.is_none() {
          ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Invalid HIP upload ID")
        } else {
          match ctx.registry().append_edited_hip_report_chunk(
            session_id,
            upload_id,
            report.offset,
            report.xml,
            report.complete,
          ) {
            Ok(crate::session_registry::HipUploadResult::Progress(upload_id)) => ServiceResult::HipUploadProgress {
              upload_id: upload_id.to_string(),
            },
            Ok(crate::session_registry::HipUploadResult::Stored(report_id)) => ServiceResult::StoredHipReport {
              report_id: report_id.to_string(),
            },
            Err(_) => ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Invalid HIP report upload"),
          }
        };
        if control.send(ConnectionCommand::Reply { id, result }).is_err() {
          pending_requests.remove(&id);
          control.close(CloseReason::InternalError);
        }
        return Ok(());
      }

      if let ServiceRequest::ReadHipPreviewChunk(chunk) = request {
        let result = Uuid::parse_str(&chunk.preview_id)
          .ok()
          .and_then(|preview_id| {
            ctx
              .registry()
              .hip_preview_chunk(session_id, preview_id, chunk.offset)
              .ok()
              .map(|(xml, complete)| ServiceResult::HipPreviewChunk {
                preview_id: preview_id.to_string(),
                offset: chunk.offset,
                xml,
                complete,
                windows_updates: None,
              })
          })
          .unwrap_or_else(|| ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "HIP preview is unavailable"));
        control.send(ConnectionCommand::Reply { id, result }).map_err(|_| ())?;
        return Ok(());
      }

      if let ServiceRequest::GetLastSubmittedHipReport = request {
        let result = match ctx.registry().last_successful_hip_report(session_id) {
          Ok(Some(report)) => match ctx.registry().store_hip_preview(session_id, report.to_string()) {
            Ok(preview_id) => match ctx.registry().hip_preview_chunk(session_id, preview_id, 0) {
              Ok((xml, complete)) => ServiceResult::HipPreviewChunk {
                preview_id: preview_id.to_string(),
                offset: 0,
                xml,
                complete,
                windows_updates: None,
              },
              Err(_) => ServiceResult::rejected(ServiceErrorCode::Internal, "Submitted HIP report is unavailable"),
            },
            Err(_) => ServiceResult::rejected(ServiceErrorCode::Internal, "Submitted HIP report is unavailable"),
          },
          Ok(None) => ServiceResult::NoSubmittedHipReport,
          Err(_) => ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Session is unavailable"),
        };
        control.send(ConnectionCommand::Reply { id, result }).map_err(|_| ())?;
        return Ok(());
      }

      if let ServiceRequest::GetHipApprovalStatus { approval_id } = request {
        let result = if let Some(uid) = desktop_uid.filter(|uid| *uid != 0) {
          #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
          {
            match gpservice::hip_approval::status(&approval_id, uid) {
              Ok(status) => ServiceResult::HipApprovalStatus(status),
              Err(_) => ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Invalid HIP approval ID"),
            }
          }
          #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
          {
            let _ = (uid, approval_id);
            ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "HIP script approvals are unavailable")
          }
        } else {
          ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Desktop user is unavailable")
        };
        control.send(ConnectionCommand::Reply { id, result }).map_err(|_| ())?;
        return Ok(());
      }

      if let ServiceRequest::PreviewHipReport(preview) = request {
        #[cfg(windows)]
        if preview.client_os == gpapi::os_profile::ClientOs::Windows && matches!(preview.source, HipSource::Generated) {
          ctx.patch_checks.check_if_due();
        }
        let edited_report = if let HipSource::Edited { report_id } = &preview.source {
          let report_id = match Uuid::parse_str(report_id) {
            Ok(id) => id,
            Err(_) => {
              control
                .send(ConnectionCommand::Reply {
                  id,
                  result: ServiceResult::rejected(ServiceErrorCode::InvalidRequest, "Invalid HIP report ID"),
                })
                .map_err(|_| ())?;
              return Ok(());
            }
          };
          match ctx.registry().edited_hip_report(session_id, report_id) {
            Ok(report) => Some(report),
            Err(_) => {
              control
                .send(ConnectionCommand::Reply {
                  id,
                  result: ServiceResult::rejected(
                    ServiceErrorCode::InvalidRequest,
                    "HIP report is unavailable for this session",
                  ),
                })
                .map_err(|_| ())?;
              return Ok(());
            }
          }
        } else {
          None
        };
        if !ctx
          .hip_previews
          .start(crate::hip_preview::PreviewJob {
            session_id,
            request_id: id,
            request: preview,
            edited_report,
            desktop_uid,
            identity: ctx.host_identity().await,
            registry: Arc::clone(ctx.registry()),
            connection: control.clone(),
          })
          .await
        {
          control
            .send(ConnectionCommand::Reply {
              id,
              result: ServiceResult::rejected(ServiceErrorCode::Busy, "HIP preview is already running"),
            })
            .map_err(|_| ())?;
        }
        return Ok(());
      }

      let dispatcher = ctx.dispatcher();
      let request = match dispatcher.dispatch_lifecycle(
        request,
        desktop_uid,
        None,
        Some(crate::request_dispatcher::SessionAuthority {
          registry: Arc::clone(ctx.registry()),
          session_id,
          generation,
        }),
      ) {
        Ok(request) => request,
        Err(result) => {
          if control.send(ConnectionCommand::Reply { id, result }).is_err() {
            pending_requests.remove(&id);
            control.close(CloseReason::InternalError);
          }
          return Ok(());
        }
      };
      let control = control.clone();
      tokio::spawn(async move {
        let result = dispatcher.dispatch_pending(request).await;
        control.send_reply(id, result).await;
      });
      Ok(())
    }
  }
}
