use std::{
  error::Error,
  fmt::{self, Display, Formatter},
  time::Duration,
};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use gpapi::{
  service::{
    request::{UpdateGuiRequest, WsRequest},
    transport::{
      ClientMessage, ClientPrelude, MAX_WS_MESSAGE, NoiseInitiator, NoiseTransport, ServerMessage, ServerPrelude,
      ServiceResult, SessionCredential,
    },
  },
  utils::{checksum::verify_checksum, endpoint::ws_endpoint},
};
use log::{info, warn};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::{
  MaybeTlsStream, WebSocketStream, connect_async_with_config,
  tungstenite::{Message, protocol::WebSocketConfig},
};
use uuid::Uuid;

use crate::downloader::{download_file, fetch_checksum};

#[cfg(target_env = "musl")]
const GUI_LIBC_SUFFIX: &str = "-musl";

#[cfg(not(target_env = "musl"))]
const GUI_LIBC_SUFFIX: &str = "";

fn gui_asset_name(variant: gpapi::gui::GuiVariant) -> Option<String> {
  gui_asset_name_for(variant, std::env::consts::OS, std::env::consts::ARCH, GUI_LIBC_SUFFIX)
}

fn gui_asset_name_for(variant: gpapi::gui::GuiVariant, os: &str, arch: &str, libc_suffix: &str) -> Option<String> {
  if os == "linux" && matches!(arch, "x86_64" | "aarch64") {
    return Some(format!("{}_{arch}{libc_suffix}.bin.tar.xz", variant.binary_name()));
  }
  if variant == gpapi::gui::GuiVariant::Nsh {
    return None;
  }
  let name = match (os, arch) {
    ("freebsd", "x86_64") => "gpgui_freebsd_amd64.bin.tar.xz".to_owned(),
    ("freebsd", "aarch64") => "gpgui_freebsd_arm64.bin.tar.xz".to_owned(),
    ("openbsd", "x86_64") => "gpgui_openbsd_amd64.bin.tar.xz".to_owned(),
    ("openbsd", "aarch64") => "gpgui_openbsd_arm64.bin.tar.xz".to_owned(),
    _ => return None,
  };
  Some(name)
}

pub struct Installer {
  command_tx: mpsc::Sender<InstallCommand>,
}

struct InstallCommand {
  request: UpdateGuiRequest,
  reply: oneshot::Sender<anyhow::Result<()>>,
}

impl Installer {
  pub fn new(credential: SessionCredential, credential_lease: watch::Receiver<bool>) -> Self {
    let (command_tx, command_rx) = mpsc::channel(1);
    tokio::spawn(run_installer(credential, credential_lease, command_rx));
    Self { command_tx }
  }

  async fn install(&self, path: &str, checksum: &str, variant: gpapi::gui::GuiVariant) -> anyhow::Result<()> {
    let request = UpdateGuiRequest {
      path: path.to_string(),
      checksum: checksum.to_string(),
      variant,
    };
    let (reply, result) = oneshot::channel();
    self
      .command_tx
      .send(InstallCommand { request, reply })
      .await
      .context("Authenticated GUI installer is unavailable")?;
    tokio::time::timeout(Duration::from_secs(60), result)
      .await
      .context("Service update request timed out")?
      .context("Authenticated GUI installer stopped before replying")?
  }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug)]
struct TerminalConnectError(String);

impl Display for TerminalConnectError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl Error for TerminalConnectError {}

async fn run_installer(
  credential: SessionCredential,
  mut credential_lease: watch::Receiver<bool>,
  mut commands: mpsc::Receiver<InstallCommand>,
) {
  let mut pending = None;

  loop {
    if !*credential_lease.borrow() {
      return;
    }

    let connection = tokio::select! {
      changed = credential_lease.changed() => {
        if changed.is_err() || !*credential_lease.borrow() {
          return;
        }
        continue;
      }
      result = tokio::time::timeout(Duration::from_secs(5), connect_installer(&credential)) => {
        match result {
          Ok(result) => result,
          Err(_) => Err(anyhow::anyhow!("Authenticated GUI installer handshake timed out")),
        }
      }
    };

    match connection {
      Ok((mut socket, mut noise)) => {
        info!("Authenticated GUI installer connected");
        match run_installer_connection(
          &mut socket,
          &mut noise,
          &mut credential_lease,
          &mut commands,
          &mut pending,
        )
        .await
        {
          Ok(ConnectionEnd::CredentialLeaseEnded | ConnectionEnd::CommandsClosed) => return,
          Err(err) => warn!("Authenticated GUI installer connection lost: {err}"),
        }
      }
      Err(err) if err.is::<TerminalConnectError>() => {
        warn!("Authenticated GUI installer stopped: {err}");
        return;
      }
      Err(err) => warn!("Authenticated GUI installer connection failed: {err}"),
    }

    tokio::select! {
      changed = credential_lease.changed() => {
        if changed.is_err() || !*credential_lease.borrow() {
          return;
        }
      }
      _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
  }
}

enum ConnectionEnd {
  CredentialLeaseEnded,
  CommandsClosed,
}

async fn run_installer_connection(
  socket: &mut Socket,
  noise: &mut NoiseTransport,
  credential_lease: &mut watch::Receiver<bool>,
  commands: &mut mpsc::Receiver<InstallCommand>,
  pending: &mut Option<InstallCommand>,
) -> anyhow::Result<ConnectionEnd> {
  if pending.as_ref().is_some_and(|command| command.reply.is_closed()) {
    pending.take();
  }
  let mut pending_id = match pending.as_ref() {
    Some(command) => Some(send_install_command(socket, noise, command).await?),
    None => None,
  };

  loop {
    tokio::select! {
      changed = credential_lease.changed() => {
        if changed.is_err() || !*credential_lease.borrow() {
          return Ok(ConnectionEnd::CredentialLeaseEnded);
        }
      }
      command = commands.recv() => {
        let Some(command) = command else { return Ok(ConnectionEnd::CommandsClosed) };
        if command.reply.is_closed() {
          continue;
        }
        if pending.is_some() {
          let _ = command.reply.send(Err(anyhow::anyhow!("GUI installation is already pending")));
          continue;
        }
        *pending = Some(command);
        pending_id = Some(send_install_command(socket, noise, pending.as_ref().unwrap()).await?);
      }
      frame = socket.next() => {
        match frame.context("Service closed the authenticated GUI installer")?? {
          Message::Binary(data) => match noise.decrypt::<ServerMessage>(&data)? {
            ServerMessage::Reply { id, result } => {
              if pending_id != Some(id) {
                bail!("Service sent a mismatched GUI installation reply");
              }
              let Some(command) = pending.take() else {
                bail!("Service sent an unexpected GUI installation reply");
              };
              pending_id = None;
              let result = match result {
                ServiceResult::Accepted => Ok(()),
                ServiceResult::Rejected(rejection) => Err(anyhow::anyhow!(
                  "Service rejected GUI installation ({:?}): {}",
                  rejection.code(),
                  rejection.message()
                )),
                _ => Err(anyhow::anyhow!("Service sent an unexpected GUI installation reply")),
              };
              let _ = command.reply.send(result);
            }
            ServerMessage::Event { .. } | ServerMessage::Snapshot { .. } | ServerMessage::TunnelStatistics { .. } => {}
            ServerMessage::Attached { .. } => bail!("Service sent a duplicate attach response"),
          },
          Message::Ping(data) => socket.send(Message::Pong(data)).await?,
          Message::Pong(_) => {}
          Message::Close(_) => bail!("Service closed the authenticated GUI installer"),
          _ => bail!("Service sent an unexpected WebSocket frame"),
        }
      }
    }
  }
}

async fn send_install_command(
  socket: &mut Socket,
  noise: &mut NoiseTransport,
  command: &InstallCommand,
) -> anyhow::Result<Uuid> {
  let id = Uuid::new_v4();
  send_client_message(
    socket,
    noise,
    &ClientMessage::Request {
      id,
      request: WsRequest::UpdateGui(command.request.clone()),
    },
  )
  .await?;
  Ok(id)
}

async fn connect_installer(credential: &SessionCredential) -> anyhow::Result<(Socket, NoiseTransport)> {
  let endpoint = ws_endpoint().await?;
  connect_installer_at(credential, &endpoint).await
}

async fn connect_installer_at(
  credential: &SessionCredential,
  endpoint: &str,
) -> anyhow::Result<(Socket, NoiseTransport)> {
  if credential.product_version() != env!("CARGO_PKG_VERSION") {
    return Err(TerminalConnectError("Service credential version does not match gpgui-helper".to_owned()).into());
  }
  let config = WebSocketConfig::default()
    .max_message_size(Some(MAX_WS_MESSAGE))
    .max_frame_size(Some(MAX_WS_MESSAGE));
  let (mut socket, _) = connect_async_with_config(endpoint, Some(config), false).await?;
  let prelude = ClientPrelude {
    product_version: credential.product_version().to_owned(),
    hip_protocol_version: gpapi::service::transport::HIP_PROTOCOL_VERSION,
    service_instance_id: credential.service_instance_id(),
    session_id: credential.session_id(),
  };
  socket.send(Message::Binary(prelude.encode()?.into())).await?;
  let server_prelude = ServerPrelude::decode(&receive_binary(&mut socket).await?)
    .map_err(|err| TerminalConnectError(format!("Service sent an invalid update-session response: {err}")))?;
  match server_prelude {
    ServerPrelude::Ready => {}
    ServerPrelude::Rejected(reason) => {
      return Err(TerminalConnectError(format!("Service rejected the update session: {reason:?}")).into());
    }
  }

  let mut initiator = NoiseInitiator::new(
    credential.product_version(),
    credential.service_instance_id(),
    credential.session_id(),
    credential.secret(),
  )?;
  socket.send(Message::Binary(initiator.write_first()?.into())).await?;
  let mut noise = initiator.read_response(&receive_binary(&mut socket).await?)?;
  send_client_message(
    &mut socket,
    &mut noise,
    &ClientMessage::Attach {
      last_event_revision: None,
    },
  )
  .await?;
  if !matches!(
    receive_server_message(&mut socket, &mut noise).await?,
    ServerMessage::Attached { .. }
  ) {
    bail!("Service did not attach the update session");
  }

  Ok((socket, noise))
}

async fn send_client_message(
  socket: &mut Socket,
  noise: &mut NoiseTransport,
  message: &ClientMessage,
) -> anyhow::Result<()> {
  socket.send(Message::Binary(noise.encrypt(message)?.into())).await?;
  Ok(())
}

async fn receive_server_message(socket: &mut Socket, noise: &mut NoiseTransport) -> anyhow::Result<ServerMessage> {
  Ok(noise.decrypt(&receive_binary(socket).await?)?)
}

async fn receive_binary(socket: &mut Socket) -> anyhow::Result<Vec<u8>> {
  match socket.next().await {
    Some(Ok(Message::Binary(data))) => Ok(data.to_vec()),
    Some(Ok(_)) => bail!("Service sent an unexpected handshake frame"),
    Some(Err(err)) => Err(err.into()),
    None => bail!("Service closed during handshake"),
  }
}

pub struct GuiUpdater {
  file_url: String,
  variant: gpapi::gui::GuiVariant,
  installer: Installer,
}

impl GuiUpdater {
  pub fn new(version: &str, variant: gpapi::gui::GuiVariant, installer: Installer) -> anyhow::Result<Self> {
    let asset_name = gui_asset_name(variant).context("GUI updates are not supported on this platform")?;
    let release_tag = if cfg!(debug_assertions) || option_env!("SNAPSHOT") == Some("true") {
      String::from("snapshot")
    } else {
      format!("v{version}")
    };

    let file_url =
      format!("https://github.com/yuezk/GlobalProtect-openconnect/releases/download/{release_tag}/{asset_name}");
    Ok(Self {
      file_url,
      variant,
      installer,
    })
  }

  pub async fn update(&self, progress: watch::Sender<Option<f64>>) -> anyhow::Result<()> {
    let file_url = &self.file_url;
    let checksum_url = format!("{file_url}.sha256");

    info!("Downloading file: {}", file_url);

    let client = gpapi::utils::request::client_builder().build()?;
    let (file, checksum) = tokio::try_join!(
      download_file(&client, file_url, progress),
      fetch_checksum(&client, &checksum_url)
    )
    .context("Download failed")?;
    let path = file.into_temp_path();
    let file_path = path.to_string_lossy();
    verify_checksum(&file_path, &checksum).context("Checksum verification failed")?;
    self
      .installer
      .install(&file_path, &checksum, self.variant)
      .await
      .context("Install failed")
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use gpapi::gui::GuiVariant;
  use gpapi::service::{
    transport::{ClientPrelude, NoiseResponder},
    vpn_env::{HostInfo, VpnEnv},
    vpn_state::VpnState,
  };
  use tokio::net::TcpListener;
  use tokio_tungstenite::accept_async;

  use super::*;

  #[test]
  fn selects_platform_specific_gui_assets() {
    assert_eq!(
      gui_asset_name_for(GuiVariant::Tauri, "linux", "x86_64", ""),
      Some("gpgui_x86_64.bin.tar.xz".to_owned())
    );
    assert_eq!(
      gui_asset_name_for(GuiVariant::Tauri, "linux", "aarch64", "-musl"),
      Some("gpgui_aarch64-musl.bin.tar.xz".to_owned())
    );
    assert_eq!(
      gui_asset_name_for(GuiVariant::Tauri, "freebsd", "x86_64", ""),
      Some("gpgui_freebsd_amd64.bin.tar.xz".to_owned())
    );
    assert_eq!(
      gui_asset_name_for(GuiVariant::Tauri, "openbsd", "aarch64", ""),
      Some("gpgui_openbsd_arm64.bin.tar.xz".to_owned())
    );
  }

  #[test]
  fn nsh_assets_are_linux_only_and_use_the_nsh_binary_archive() {
    assert_eq!(
      gui_asset_name_for(GuiVariant::Nsh, "linux", "x86_64", ""),
      Some("gpgui-nsh_x86_64.bin.tar.xz".into())
    );
    assert_eq!(
      gui_asset_name_for(GuiVariant::Nsh, "linux", "aarch64", "-musl"),
      Some("gpgui-nsh_aarch64-musl.bin.tar.xz".into())
    );
    for os in ["freebsd", "openbsd"] {
      assert_eq!(gui_asset_name_for(GuiVariant::Nsh, os, "x86_64", ""), None);
    }
  }

  async fn local_update(checksum: String) -> (GuiUpdater, mpsc::Receiver<InstallCommand>) {
    use axum::{Router, routing::get};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file_url = format!("http://{}/gui", listener.local_addr().unwrap());
    let routes = Router::new()
      .route("/gui", get(|| async { "archive" }))
      .route("/gui.sha256", get(|| async move { checksum }));
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let (command_tx, commands) = mpsc::channel(1);
    let updater = GuiUpdater {
      file_url,
      variant: GuiVariant::Tauri,
      installer: Installer { command_tx },
    };
    (updater, commands)
  }

  #[tokio::test]
  async fn verified_download_stays_available_until_the_installer_replies() {
    let checksum = gpapi::utils::checksum::sha256_hex("archive");
    let (updater, mut commands) = local_update(checksum.clone()).await;
    let (progress, latest) = watch::channel(None);
    let update = tokio::spawn(async move { updater.update(progress).await });
    let command = commands.recv().await.expect("install request");
    assert_eq!(*latest.borrow(), Some(100.));
    assert_eq!(command.request.variant, GuiVariant::Tauri);
    assert_eq!(command.request.checksum, checksum);
    assert_eq!(std::fs::read(&command.request.path).unwrap(), b"archive");
    command.reply.send(Ok(())).unwrap();
    update.await.unwrap().unwrap();
    assert!(!std::path::Path::new(&command.request.path).exists());
  }

  #[tokio::test]
  async fn checksum_mismatch_never_reaches_the_installer() {
    let (updater, mut commands) = local_update("wrong checksum".into()).await;
    let (progress, _) = watch::channel(None);
    tokio::select! {
      result = updater.update(progress) => assert!(format!("{:#}", result.unwrap_err()).contains("Checksum mismatch")),
      _ = commands.recv() => panic!("unverified download sent for installation"),
    }
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  #[ignore = "requires a GTK display"]
  async fn download_window_closes_after_successful_install() {
    let (updater, mut commands) = local_update(gpapi::utils::checksum::sha256_hex("archive")).await;
    let (lease, receiver) = watch::channel(true);
    let install = tokio::spawn(async move {
      let command = commands.recv().await.expect("install request");
      command.reply.send(Ok(())).unwrap();
    });
    let timeout = tokio::spawn(async move {
      tokio::time::sleep(Duration::from_secs(5)).await;
      lease.send_replace(false);
    });
    crate::app::run(updater, receiver, gpapi::gui::GuiTheme::System).unwrap();
    assert!(!timeout.is_finished(), "window stayed open after installation");
    timeout.abort();
    install.await.unwrap();
  }

  #[tokio::test]
  async fn pending_install_reconnects_with_a_fresh_handshake() {
    let credential = Arc::new(SessionCredential::generate(Uuid::new_v4(), env!("CARGO_PKG_VERSION")).unwrap());
    let (command_tx, mut commands) = mpsc::channel(1);
    let (reply_tx, reply_rx) = oneshot::channel();
    command_tx
      .send(InstallCommand {
        request: UpdateGuiRequest {
          path: "/tmp/gpgui-update".to_owned(),
          checksum: "checksum".to_owned(),
          variant: gpapi::gui::GuiVariant::Tauri,
        },
        reply: reply_tx,
      })
      .await
      .unwrap();
    let (_lease_tx, mut credential_lease) = watch::channel(true);
    let mut pending = None;

    let (first_endpoint, first_service) = spawn_test_service(Arc::clone(&credential), false).await;
    let (mut socket, mut noise) = connect_installer_at(&credential, &first_endpoint).await.unwrap();
    assert!(
      run_installer_connection(
        &mut socket,
        &mut noise,
        &mut credential_lease,
        &mut commands,
        &mut pending,
      )
      .await
      .is_err()
    );
    first_service.await.unwrap();
    assert!(pending.is_some());

    let (second_endpoint, second_service) = spawn_test_service(Arc::clone(&credential), true).await;
    let (mut socket, mut noise) = connect_installer_at(&credential, &second_endpoint).await.unwrap();
    assert!(
      run_installer_connection(
        &mut socket,
        &mut noise,
        &mut credential_lease,
        &mut commands,
        &mut pending,
      )
      .await
      .is_err()
    );
    second_service.await.unwrap();
    assert!(pending.is_none());
    assert!(reply_rx.await.unwrap().is_ok());
  }

  #[tokio::test]
  async fn credential_version_mismatch_is_terminal() {
    let credential = SessionCredential::generate(Uuid::new_v4(), "different-version").unwrap();
    let Err(err) = connect_installer_at(&credential, "ws://127.0.0.1:1/ws").await else {
      panic!("version mismatch should fail before connecting");
    };
    assert!(err.is::<TerminalConnectError>());
  }

  async fn spawn_test_service(
    credential: Arc<SessionCredential>,
    reply: bool,
  ) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/ws", listener.local_addr().unwrap());
    let service = tokio::spawn(async move {
      let (stream, _) = listener.accept().await.unwrap();
      let mut socket = accept_async(stream).await.unwrap();
      let prelude = match socket.next().await.unwrap().unwrap() {
        Message::Binary(data) => ClientPrelude::decode(&data).unwrap(),
        frame => panic!("unexpected prelude frame: {frame:?}"),
      };
      assert_eq!(prelude.service_instance_id, credential.service_instance_id());
      assert_eq!(prelude.session_id, credential.session_id());
      socket
        .send(Message::Binary(ServerPrelude::Ready.encode().unwrap().into()))
        .await
        .unwrap();

      let mut responder = NoiseResponder::new(
        credential.product_version(),
        credential.service_instance_id(),
        credential.session_id(),
        credential.secret(),
      )
      .unwrap();
      let first = match socket.next().await.unwrap().unwrap() {
        Message::Binary(data) => data,
        frame => panic!("unexpected handshake frame: {frame:?}"),
      };
      responder.read_first(&first).unwrap();
      let (response, mut noise) = responder.write_response().unwrap();
      socket.send(Message::Binary(response.into())).await.unwrap();

      let attach = match socket.next().await.unwrap().unwrap() {
        Message::Binary(data) => data,
        frame => panic!("unexpected attach frame: {frame:?}"),
      };
      assert!(matches!(
        noise.decrypt::<ClientMessage>(&attach).unwrap(),
        ClientMessage::Attach { .. }
      ));
      let attached = ServerMessage::Attached {
        connection_id: Uuid::new_v4(),
        current_revision: 0,
        snapshot: VpnEnv {
          vpn_state: VpnState::Disconnected,
          tunnel_state: None,
          vpnc_script: None,
          auth_executable: String::new(),
          host_info: HostInfo {
            host_identity: gpapi::os_profile::desktop::collect_identity(),
          },
        },
      };
      socket
        .send(Message::Binary(noise.encrypt(&attached).unwrap().into()))
        .await
        .unwrap();

      let request = match socket.next().await.unwrap().unwrap() {
        Message::Binary(data) => noise.decrypt::<ClientMessage>(&data).unwrap(),
        frame => panic!("unexpected request frame: {frame:?}"),
      };
      let ClientMessage::Request {
        id,
        request: WsRequest::UpdateGui(update),
      } = request
      else {
        panic!("unexpected installer request");
      };
      assert_eq!(update.path, "/tmp/gpgui-update");
      if reply {
        let message = ServerMessage::Reply {
          id,
          result: ServiceResult::Accepted,
        };
        socket
          .send(Message::Binary(noise.encrypt(&message).unwrap().into()))
          .await
          .unwrap();
      }
      socket.close(None).await.unwrap();
    });
    (endpoint, service)
  }
}
