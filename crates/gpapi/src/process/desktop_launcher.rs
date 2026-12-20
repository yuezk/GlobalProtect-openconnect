use std::{
  collections::HashMap,
  fs::{File, OpenOptions},
  path::Path,
  process::{ExitStatus, Stdio},
  sync::Arc,
};

use super::rendering_recovery::RecoveryState;
use crate::service::transport::{DESKTOP_GUI_EXITED, DESKTOP_RENDERING_RETRY};
use anyhow::{Context, ensure};
use common::binary_paths;
use log::warn;
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  process::Command,
};
use tokio_util::sync::CancellationToken;

use super::{
  CommandExt,
  gui_launcher::{GuiLaunchMode, GuiLauncher},
};
use crate::gui::DesktopActivation;
pub type ChildChannels = tokio::sync::Mutex<tokio::net::UnixStream>;

/// Owns the desktop GUI and its privileged service without leaving the desktop session.
pub struct DesktopLauncher<'a> {
  version: &'a str,
  #[cfg(target_os = "linux")]
  interface: Option<crate::gui::GuiVariant>,
  mode: GuiLaunchMode,
  log_file: Option<String>,
}

impl<'a> DesktopLauncher<'a> {
  /// Plain launches raise the existing window. Explicit selections require a cold launch.
  pub async fn activate_or_reject_existing(&self) -> anyhow::Result<bool> {
    let path = common::paths::service_lock_file().with_extension("sock");
    let mut stream = match tokio::net::UnixStream::connect(path).await {
      Ok(stream) => stream,
      Err(err)
        if matches!(
          err.kind(),
          std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ) =>
      {
        return Ok(false);
      }
      Err(err) => return Err(err.into()),
    };
    ensure!(stream.peer_cred()?.uid() == 0, "Unexpected activation server owner");
    #[cfg(target_os = "linux")]
    let explicit = self.interface.is_some();
    #[cfg(not(target_os = "linux"))]
    let explicit = false;
    self.activate(&mut stream, explicit).await
  }
  async fn activate(&self, stream: &mut tokio::net::UnixStream, explicit: bool) -> anyhow::Result<bool> {
    let raise = self.mode == GuiLaunchMode::Manual && !explicit;
    let activation = if raise {
      DesktopActivation::from_environment()
    } else {
      None
    };
    let data = serde_json::to_vec(&activation)?;
    ensure!(data.len() <= 4096, "Desktop activation too large");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
      stream.write_u8(u8::from(raise)).await?;
      stream.write_u16(data.len() as u16).await?;
      stream.write_all(&data).await?;
      ensure!(stream.read_u8().await? == 1, "Activation failed");
      anyhow::Ok(())
    })
    .await??;
    ensure!(
      !explicit,
      "GP Connect is already running. Quit GP Connect and run this command again."
    );
    Ok(true)
  }
  #[cfg(target_os = "linux")]
  pub fn interface(mut self, interface: Option<crate::gui::GuiVariant>) -> Self {
    self.interface = interface;
    self
  }

  pub fn new(version: &'a str) -> Self {
    Self {
      version,
      #[cfg(target_os = "linux")]
      interface: None,
      mode: GuiLaunchMode::Manual,
      log_file: None,
    }
  }

  pub fn mode(mut self, mode: GuiLaunchMode) -> Self {
    self.mode = mode;
    self
  }

  pub fn log_file(mut self, log_file: &str) -> Self {
    self.log_file = Some(log_file.to_owned());
    self
  }

  pub async fn launch(&self) -> anyhow::Result<ExitStatus> {
    ensure!(
      uzers::get_effective_uid() != 0,
      "The desktop launcher must not run as root"
    );
    let (supervisor, service_socket) = std::os::unix::net::UnixStream::pair()?;
    supervisor.set_nonblocking(true)?;
    let (mut output, mut input) = tokio::net::UnixStream::from_std(supervisor)?.into_split();
    let mut command = Command::new_pkexec(binary_paths::gpservice());
    command
      .arg("--desktop-ipc")
      .stdin(Stdio::from(std::os::fd::OwnedFd::from(service_socket)))
      .stdout(Stdio::null());
    if let Some(path) = &self.log_file {
      command.stderr(Stdio::from(create_log_file(Path::new(path))?));
    }
    let mut service = command.spawn().context("Failed to start the privileged service")?;
    drop(command);
    let mut received_channels = false;
    let mut cancelled = false;
    let cancellation = CancellationToken::new();
    let mut recovery = RecoveryState::default();
    #[cfg(target_os = "linux")]
    let switch_listener = super::gui_switch::SwitchListener::new()?;
    let result = {
      let operation = async {
        let mut mode = self.mode;
        #[cfg(target_os = "linux")]
        let mut explicit_interface = self.interface;
        let mut expecting_renewal = false;
        loop {
          let channels = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            result = read_channels(&mut output,self.version) => result?,
          };
          let Some(channels) = channels else {
            ensure!(
              !expecting_renewal,
              "Service closed before issuing the recovery channels"
            );
            return Ok(());
          };
          expecting_renewal = false;
          received_channels = true;

          let mut envs: HashMap<String, String> = std::env::vars().collect();
          #[cfg(target_os = "linux")]
          envs.insert(
            super::gui_switch::SOCKET_ENV.into(),
            switch_listener.path().to_string_lossy().into_owned(),
          );
          if recovery.dmabuf_disabled() {
            envs.insert("WEBKIT_DISABLE_DMABUF_RENDERER".into(), "1".into());
          }
          if let Some(path) = &self.log_file {
            envs.insert("GP_LOG_FILE".into(), path.clone());
          }
          #[cfg(not(target_os = "linux"))]
          let mut unexpected = [0];
          // Keep program resolution and launch under the same cancellation and recovery budget.
          let outcome = {
            let attempt = async {
              #[cfg(target_os = "linux")]
              let variant = {
                let requested = match explicit_interface {
                  Some(variant) => Some(variant),
                  None => crate::gui::saved_preference()?,
                };
                super::nsh_runtime::select(requested, &mut input, &mut output)
                  .await
                  .context(super::nsh_runtime::TAURI_RECOVERY)?
              };
              #[cfg(not(target_os = "linux"))]
              let variant = crate::gui::GuiVariant::Tauri;
              let launcher = GuiLauncher::new(self.version, Arc::new(channels), variant)
                .envs(envs)
                .mode(mode);
              let program = launcher.resolve_program(&cancellation).await?;
              #[cfg(target_os = "linux")]
              return launcher
                .launch_with_switches(
                  &program,
                  &cancellation,
                  &switch_listener.listener,
                  &mut explicit_interface,
                  &mut input,
                  &mut output,
                )
                .await;
              #[cfg(not(target_os = "linux"))]
              launcher.launch_program(&program, &cancellation).await
            };
            tokio::pin!(attempt);
            tokio::select! {
              biased;
              _ = cancellation.cancelled() => { let _ = attempt.await; return Ok(()); }
              result = &mut attempt => result,
              status = service.wait() => {
                cancellation.cancel(); let _ = attempt.await;
                anyhow::bail!("The privileged service exited while the GUI was running: {}", status?);
              }
              result = async {
                #[cfg(not(target_os = "linux"))]
                return output.read(&mut unexpected).await;
                #[cfg(target_os = "linux")]
                std::future::pending::<std::io::Result<usize>>().await
              } => {
                cancellation.cancel(); let _ = attempt.await;
                ensure!(result? == 0, "Unexpected service channels data while the GUI is running");
                anyhow::bail!("The privileged service closed its control channel");
              }
            }
          };
          if cancellation.is_cancelled() {
            return Ok(());
          }
          match outcome {
            Err(error) if recovery.recover(&error) => {
              if recovery.shared_memory() {
                warn!("{error}; restarting the desktop launch with compatibility graphics");
              } else {
                warn!("{error}; restarting the desktop launch with DMABUF disabled and opaque windows");
              }
              expecting_renewal = true;
              input.write_all(&[DESKTOP_RENDERING_RETRY]).await?;
            }
            Err(error) => return Err(recovery.terminal(error)),
            Ok(_) => {
              input.write_all(&[DESKTOP_GUI_EXITED]).await?;
              mode = GuiLaunchMode::Manual;
            }
          }
        }
      };
      tokio::pin!(operation);
      let result = tokio::select! {
        biased;
        _ = crate::utils::shutdown_signal() => {
          cancelled = true;
          cancellation.cancel();
          operation.await
        },
        result = &mut operation => result,
      };
      result
    };
    let result = recovery.finish(result);
    // EOF lets the service revoke the channels and disconnect the VPN gracefully.
    drop(input);
    if cancelled && !received_channels {
      // pkexec is still user-owned during authorization. After elevation, EOF owns shutdown.
      if let Err(error) = service.start_kill()
        && error.kind() != std::io::ErrorKind::PermissionDenied
      {
        return Err(error.into());
      }
    }
    let status = service.wait().await?;
    result?;
    ensure!(
      cancelled || status.success(),
      "The privileged service exited with {status}"
    );
    Ok(status)
  }
}

fn create_log_file(path: &Path) -> std::io::Result<File> {
  // Start a fresh desktop session, then let both processes append without overwriting each other.
  File::create(path)?;
  OpenOptions::new().append(true).open(path)
}

pub(super) async fn read_channels(
  reader: &mut tokio::net::unix::OwnedReadHalf,
  version: &str,
) -> anyhow::Result<Option<ChildChannels>> {
  let mut marker = [0];
  if reader.read(&mut marker).await? == 0 {
    return Ok(None);
  }
  ensure!(marker == [1], "Invalid supervisor response");
  let mut stream = crate::service::transport::ipc::unix::receive(reader.as_ref()).await?;
  let size = stream.read_u8().await?;
  let mut data = vec![0; usize::from(size)];
  stream.read_exact(&mut data).await?;
  ensure!(data == version.as_bytes(), "Service product version mismatch");
  Ok(Some(ChildChannels::new(stream)))
}
#[cfg(test)]
pub(super) fn test_channels() -> ChildChannels {
  let (client, mut server) = tokio::net::UnixStream::pair().unwrap();
  tokio::spawn(async move {
    while let Ok(Some(mut peer)) = crate::service::transport::ipc::unix::next_stream(&mut server).await {
      let _ = peer.read_u8().await;
    }
  });
  ChildChannels::new(client)
}
#[cfg(test)]
mod tests {
  use std::io::Write;

  use super::*;

  #[tokio::test]
  async fn only_manual_launches_raise_the_gui() {
    for (mode, explicit, expected) in [
      (GuiLaunchMode::Manual, false, 1),
      (GuiLaunchMode::Autostart, false, 0),
      (GuiLaunchMode::Minimized, false, 0),
      (GuiLaunchMode::Manual, true, 0),
    ] {
      let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
      let peer = tokio::spawn(async move {
        assert_eq!(server.read_u8().await.unwrap(), expected);
        let size = server.read_u16().await.unwrap() as usize;
        assert!(size <= 4096);
        let mut bytes = vec![0; size];
        server.read_exact(&mut bytes).await.unwrap();
        server.write_u8(1).await.unwrap();
      });
      let result = DesktopLauncher::new("test")
        .mode(mode)
        .activate(&mut client, explicit)
        .await;
      peer.await.unwrap();
      if explicit {
        assert!(result.is_err())
      } else {
        assert!(result.unwrap())
      }
    }
  }
  #[test]
  fn desktop_log_starts_fresh_and_service_writes_preserve_gui_logs() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("desktop.log");
    std::fs::write(&path, "previous session\n").unwrap();
    let mut service = create_log_file(&path).unwrap();
    writeln!(service, "[gpservice] started").unwrap();
    let mut gui = OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(gui, "[gpgui] initialized").unwrap();
    writeln!(service, "[gpservice] connected").unwrap();

    assert_eq!(
      std::fs::read_to_string(&path).unwrap(),
      "[gpservice] started\n[gpgui] initialized\n[gpservice] connected\n"
    );
  }
}
