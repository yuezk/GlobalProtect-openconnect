use std::{
  error::Error,
  fmt::{self, Display, Formatter},
  time::Duration,
};

use anyhow::{Context, bail};

use gpapi::{
  service::{
    request::{ServiceRequest, UpdateGuiRequest},
    transport::{
      ClientMessage, ServerMessage, ServiceResult,
      ipc::{self, Control, Incoming, Lease},
    },
  },
  utils::checksum::verify_checksum,
};
use log::{info, warn};

use tokio::sync::{mpsc, oneshot, watch};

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
  pub fn start(session: Lease, lease: watch::Receiver<bool>) -> (Self, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let (command_tx, command_rx) = mpsc::channel(1);
    let task = tokio::spawn(run_installer(session, lease, command_rx));
    (Self { command_tx }, task)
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

type Socket = ipc::Channel<tokio::net::UnixStream>;

#[derive(Debug)]
struct TerminalConnectError(String);

impl Display for TerminalConnectError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl Error for TerminalConnectError {}

async fn run_installer(
  session: Lease,
  mut lease: watch::Receiver<bool>,
  mut commands: mpsc::Receiver<InstallCommand>,
) -> anyhow::Result<()> {
  let mut pending = None;

  loop {
    if !*lease.borrow() {
      return Ok(());
    }

    let connection = tokio::select! {
      changed = lease.changed() => {
        if changed.is_err() || !*lease.borrow() {
          return Ok(());
        }
        continue;
      }
      result = tokio::time::timeout(Duration::from_secs(5), connect_installer(&session)) => {
        match result {
          Ok(result) => result,
          Err(_) => Err(anyhow::anyhow!("Authenticated GUI installer handshake timed out")),
        }
      }
    };

    match connection {
      Ok(mut socket) => {
        info!("Authenticated GUI installer connected");
        match run_installer_connection(&mut socket, &mut lease, &mut commands, &mut pending).await {
          Ok(ConnectionEnd::LeaseEnded | ConnectionEnd::CommandsClosed) => return Ok(()),
          Err(err) => warn!("Authenticated GUI installer connection lost: {err}"),
        }
      }
      Err(err) if err.is::<TerminalConnectError>() => return Err(err),
      Err(err) => warn!("Authenticated GUI installer connection failed: {err}"),
    }

    tokio::select! {
      changed = lease.changed() => {
        if changed.is_err() || !*lease.borrow() {
          return Ok(());
        }
      }
      _ = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
  }
}

enum ConnectionEnd {
  LeaseEnded,
  CommandsClosed,
}

async fn run_installer_connection(
  socket: &mut Socket,
  lease: &mut watch::Receiver<bool>,
  commands: &mut mpsc::Receiver<InstallCommand>,
  pending: &mut Option<InstallCommand>,
) -> anyhow::Result<ConnectionEnd> {
  if pending.as_ref().is_some_and(|command| command.reply.is_closed()) {
    pending.take();
  }
  let mut pending_id = match pending.as_ref() {
    Some(command) => Some(send_install_command(socket, command).await?),
    None => None,
  };

  loop {
    tokio::select! {
      changed = lease.changed() => {
        if changed.is_err() || !*lease.borrow() {
          return Ok(ConnectionEnd::LeaseEnded);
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
        pending_id = Some(send_install_command(socket, pending.as_ref().unwrap()).await?);
      }
      frame = socket.receive::<Incoming<ServerMessage>>() => match frame? {
        Incoming::Message(ServerMessage::Reply { id, result }) => {
          if pending_id != Some(id) {
            bail!("Service sent a mismatched GUI installation reply");
          }
          let command = pending.take().context("Service sent an unexpected GUI installation reply")?;
          pending_id = None;
          let result = match result {
            ServiceResult::Accepted => Ok(()),
            ServiceResult::Rejected(rejection) => Err(anyhow::anyhow!(
              "Service rejected GUI installation ({:?}): {}", rejection.code(), rejection.message()
            )),
            _ => Err(anyhow::anyhow!("Service sent an unexpected GUI installation reply")),
          };
          let _ = command.reply.send(result);
        }
        Incoming::Message(ServerMessage::Attached { .. }) => bail!("Service sent a duplicate attach response"),
        Incoming::Message(_) | Incoming::Control(Control::Pong) => {}
        Incoming::Control(Control::Ping) => socket.send(&Control::Pong).await?,
        Incoming::Control(Control::Close { reason }) => bail!("Installer closed: {reason:?}"),
      }
    }
  }
}

async fn send_install_command(socket: &mut Socket, command: &InstallCommand) -> anyhow::Result<Uuid> {
  let id = Uuid::new_v4();
  socket
    .send(&ClientMessage::Request {
      id,
      request: ServiceRequest::UpdateGui(command.request.clone()),
    })
    .await?;
  Ok(id)
}

async fn connect_installer(session: &Lease) -> anyhow::Result<Socket> {
  let version = env!("CARGO_PKG_VERSION");
  if session.product_version() != version {
    return Err(TerminalConnectError("Service version mismatch".into()).into());
  }
  let mut socket = session.open().await?;
  if let Err(reason) = socket.attach(version).await? {
    return Err(TerminalConnectError(format!("Installer handshake rejected: {reason:?}")).into());
  }
  if !matches!(socket.receive::<ServerMessage>().await?, ServerMessage::Attached { .. }) {
    bail!("Expected installer snapshot")
  }
  Ok(socket)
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

  use gpapi::gui::GuiVariant;
  use gpapi::service::{
    transport::ServerPrelude,
    vpn_env::{HostInfo, VpnEnv},
    vpn_state::VpnState,
  };
  use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
  };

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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file_url = format!("http://{}/gui", listener.local_addr().unwrap());
    tokio::spawn(async move {
      // The archive and checksum requests can arrive in either order.
      for _ in 0..2 {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        let request = lines.next_line().await.unwrap().unwrap();
        let body = match request.split_whitespace().nth(1) {
          Some("/gui") => "archive",
          Some("/gui.sha256") => checksum.as_str(),
          _ => panic!("unexpected request: {request}"),
        };
        while lines.next_line().await.unwrap().is_some_and(|line| !line.is_empty()) {}
        let response = format!(
          "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
          body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
      }
    });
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

  fn installer_session(version: &str) -> (Lease, tokio::net::UnixStream) {
    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let (session, monitor) = Lease::start(
      ipc::SessionInfo {
        session_id: Uuid::new_v4(),
        service_instance_id: Uuid::new_v4(),
        product_version: version.into(),
        device_anchor: None,
      },
      client,
    );
    tokio::spawn(monitor);
    (session, server)
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  #[ignore = "requires a GTK display"]
  async fn download_window_propagates_install_outcome() {
    let (updater, mut commands) = local_update(gpapi::utils::checksum::sha256_hex("archive")).await;
    let install = tokio::spawn(async move {
      let command = commands.recv().await.expect("install request");
      command.reply.send(Ok(())).unwrap();
    });
    let timeout = tokio::spawn(async move {
      tokio::time::sleep(Duration::from_secs(5)).await;
      anyhow::bail!("window stayed open after installation");
    });
    crate::app::run(updater, timeout, gpapi::gui::GuiTheme::System).unwrap();
    install.await.unwrap();

    let (mut updater, _commands) = local_update(gpapi::utils::checksum::sha256_hex("archive")).await;
    let (session, _server) = installer_session("incompatible");
    let (_lease, receiver) = watch::channel(true);
    let (installer, task) = Installer::start(session, receiver);
    updater.installer = installer;
    let error = crate::app::run(updater, task, gpapi::gui::GuiTheme::System).unwrap_err();
    assert!(error.to_string().contains("Service version mismatch"));
  }

  #[tokio::test]
  async fn rejected_handshake_is_a_terminal_installer_error() {
    let (session, mut server) = installer_session(env!("CARGO_PKG_VERSION"));
    let (_lease, receiver) = watch::channel(true);
    let (_installer, task) = Installer::start(session, receiver);
    let mut socket = ipc::unix::accept(&mut server).await.unwrap().unwrap();
    let hello = socket.receive::<ipc::Hello>().await.unwrap();
    let rejection = gpapi::service::transport::HandshakeRejection::HipProtocolMismatch {
      client: hello.hip_protocol_version,
      service: hello.hip_protocol_version + 1,
    };
    socket.send(&ServerPrelude::Rejected(rejection)).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(2), task)
      .await
      .unwrap()
      .unwrap()
      .unwrap_err();
    assert!(error.to_string().contains("HipProtocolMismatch"));
  }

  #[tokio::test]
  async fn pending_install_reconnects_with_a_fresh_handshake() {
    let (session, mut server) = installer_session(env!("CARGO_PKG_VERSION"));
    let service = tokio::spawn(async move {
      let mut previous = None;
      for reply in [false, true] {
        let mut socket = ipc::unix::accept(&mut server).await.unwrap().unwrap();
        socket
          .receive::<ipc::Hello>()
          .await
          .unwrap()
          .check(env!("CARGO_PKG_VERSION"))
          .unwrap();
        socket.send(&ServerPrelude::Ready).await.unwrap();
        assert!(matches!(
          socket.receive::<ClientMessage>().await.unwrap(),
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

        socket.send(&attached).await.unwrap();
        let ClientMessage::Request {
          id,
          request: ServiceRequest::UpdateGui(update),
        } = socket.receive().await.unwrap()
        else {
          panic!("expected install")
        };
        assert_eq!(update.path, "/tmp/gpgui-update");
        assert_ne!(previous, Some(id));
        previous = Some(id);
        if reply {
          socket
            .send(&ServerMessage::Reply {
              id,
              result: ServiceResult::Accepted,
            })
            .await
            .unwrap();
        }
      }
    });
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
    let (_lease_tx, mut lease) = watch::channel(true);
    let mut pending = None;

    for retry in [false, true] {
      let mut socket = connect_installer(&session).await.unwrap();
      assert!(
        run_installer_connection(&mut socket, &mut lease, &mut commands, &mut pending)
          .await
          .is_err()
      );
      assert_eq!(pending.is_none(), retry);
    }
    service.await.unwrap();
    assert!(reply_rx.await.unwrap().is_ok());
  }
}
