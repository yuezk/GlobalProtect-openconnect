use std::{
  fs::{self, File, TryLockError},
  os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
  path::{Path, PathBuf},
};

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
use std::process::{Command, ExitStatus};

use anyhow::Context;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
use anyhow::bail;
use clap::Args;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
use common::binary_paths;
use directories::ProjectDirs;
use gpapi::process::{desktop_launcher::DesktopLauncher, gui_launcher::GuiLaunchMode};
use log::info;

#[derive(Args)]
pub(crate) struct LaunchGuiArgs {
  #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
  #[arg(
    required = false,
    conflicts_with_all = ["minimized", "autostart"],
    value_parser = parse_auth_callback,
    help = "The external-browser authentication callback URL"
  )]
  callback: Option<String>,
  #[cfg(target_os = "linux")]
  #[arg(
    long,
    value_enum,
    conflicts_with = "callback",
    help = "Launch this interface and remember it for future launches"
  )]
  interface: Option<gpapi::gui::GuiVariant>,
  #[arg(long, help = "Launch the GUI minimized")]
  minimized: bool,
  #[arg(long, hide = true, conflicts_with = "minimized")]
  autostart: bool,
}

impl LaunchGuiArgs {
  pub(crate) fn is_auth_callback(&self) -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    {
      return self.callback.is_some();
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
    false
  }
}

pub(crate) struct LaunchGuiHandler<'a> {
  args: &'a LaunchGuiArgs,
}

impl<'a> LaunchGuiHandler<'a> {
  pub(crate) fn new(args: &'a LaunchGuiArgs) -> Self {
    Self { args }
  }

  pub(crate) async fn handle(&self) -> anyhow::Result<()> {
    // `launch-gui`cannot be run as root
    let user = whoami::username().map_err(|err| anyhow::anyhow!("Failed to resolve current user: {err}"))?;
    if user == "root" {
      anyhow::bail!("`launch-gui` cannot be run as root");
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    if let Some(callback) = &self.args.callback {
      return forward_auth_callback(callback);
    }

    let dirs =
      ProjectDirs::from("com.yuezk", "GlobalProtect-openconnect", "gpclient").context("Failed to get project dirs")?;
    let lock_dir = gui_lock_dir(dirs.runtime_dir());
    let mode = if self.args.autostart {
      GuiLaunchMode::Autostart
    } else if self.args.minimized {
      GuiLaunchMode::Minimized
    } else {
      GuiLaunchMode::Manual
    };
    let launcher = DesktopLauncher::new(env!("CARGO_PKG_VERSION")).mode(mode);
    #[cfg(target_os = "linux")]
    let launcher = launcher.interface(self.args.interface);
    let log_file = dirs.data_dir().join("gpclient.log");
    let log_file_path = log_file.to_string_lossy();
    let launcher = launcher.log_file(&log_file_path);
    self
      .launch_once(&lock_dir, launcher.activate_or_reject_existing(), async {
        fs::create_dir_all(dirs.data_dir())?;
        info!("Log file: {log_file_path}");
        let exit_status = launcher.launch().await?;
        info!("Service exited with status: {exit_status}");
        Ok(())
      })
      .await
  }

  async fn launch_once(
    &self,
    lock_dir: &Path,
    activate: impl Future<Output = anyhow::Result<bool>>,
    start: impl Future<Output = anyhow::Result<()>>,
  ) -> anyhow::Result<()> {
    // Session restore and autostart can overlap before the service has an endpoint.
    let instance = try_lock_gui(lock_dir).context("Failed to lock the GP Connect desktop session")?;
    if activate.await? {
      info!("The GUI is already running");
      return Ok(());
    }
    let Some(_instance) = instance else {
      #[cfg(target_os = "linux")]
      if self.args.interface.is_some() {
        bail!("GP Connect is already starting. Quit GP Connect and run this command again.");
      }
      return Ok(());
    };

    // Keep the lock through service shutdown and any GUI restarts.
    start.await
  }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
fn forward_auth_callback(callback: &str) -> anyhow::Result<()> {
  let status = auth_callback_command(callback)
    .status()
    .context("Failed to start the authentication callback handler")?;
  ensure_auth_callback_succeeded(status)
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
fn auth_callback_command(callback: &str) -> Command {
  let mut command = Command::new(binary_paths::gpauth());
  command.args(["auth-callback", callback]);
  command
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
fn ensure_auth_callback_succeeded(status: ExitStatus) -> anyhow::Result<()> {
  if !status.success() {
    bail!("Authentication callback handler exited with {status}");
  }

  Ok(())
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", test))]
fn parse_auth_callback(callback: &str) -> Result<String, String> {
  callback
    .starts_with("globalprotectcallback:")
    .then(|| callback.to_owned())
    .ok_or_else(|| "callback URL must use the globalprotectcallback scheme".to_owned())
}

fn gui_lock_dir(runtime_dir: Option<&Path>) -> PathBuf {
  // BSD sessions and some Linux desktops have no XDG_RUNTIME_DIR.
  runtime_dir
    .map(Path::to_owned)
    .unwrap_or_else(|| PathBuf::from(format!("/tmp/gpclient-{}", uzers::get_effective_uid())))
}

fn try_lock_gui(lock_dir: &Path) -> anyhow::Result<Option<File>> {
  match fs::DirBuilder::new().mode(0o700).create(lock_dir) {
    Ok(()) => {}
    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
      let metadata = fs::symlink_metadata(lock_dir)?;
      anyhow::ensure!(
        metadata.is_dir() && metadata.uid() == uzers::get_effective_uid() && metadata.mode() & 0o077 == 0,
        "Expected a private GP Connect runtime directory at {}",
        lock_dir.display()
      );
    }
    Err(error) => return Err(error.into()),
  }

  // Leave the file in place so all launchers lock the same inode, even after a crash.
  let file = File::options()
    .write(true)
    .create(true)
    .truncate(false)
    .mode(0o600)
    .open(lock_dir.join("gui.lock"))?;
  match file.try_lock() {
    Ok(()) => Ok(Some(file)),
    Err(TryLockError::WouldBlock) => Ok(None),
    Err(TryLockError::Error(error)) => Err(error.into()),
  }
}

#[cfg(all(test, unix))]
mod tests {
  use std::os::unix::process::ExitStatusExt;

  use super::*;

  const CALLBACK: &str = "globalprotectcallback:cas-as=1&un=alice@example.com&token=token";

  #[test]
  fn gui_lock_stays_local_with_or_without_an_xdg_runtime_directory() {
    let runtime = Path::new("/run/user/1000/gpclient");
    assert_eq!(gui_lock_dir(Some(runtime)), runtime);
    let uid = uzers::get_effective_uid();
    assert_eq!(gui_lock_dir(None), PathBuf::from(format!("/tmp/gpclient-{uid}")));
  }

  #[tokio::test]
  async fn overlapping_launches_start_one_service_and_allow_restart_after_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let lock_dir = dir.path().join("gpclient");
    let args = LaunchGuiArgs {
      #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
      callback: None,
      #[cfg(target_os = "linux")]
      interface: None,
      minimized: false,
      autostart: false,
    };
    let handler = LaunchGuiHandler::new(&args);
    let starts = std::cell::Cell::new(0);
    let start = || async {
      starts.set(starts.get() + 1);
      Ok(())
    };
    handler
      .launch_once(&lock_dir, async { Ok(false) }, async {
        start().await?;
        // The first service is starting and cannot handle activation yet.
        handler.launch_once(&lock_dir, async { Ok(false) }, start()).await?;
        assert_eq!(starts.get(), 1);
        // Once ready, a manual launch must still activate the existing window.
        let mut activated = false;
        handler
          .launch_once(
            &lock_dir,
            async {
              activated = true;
              Ok(true)
            },
            start(),
          )
          .await?;
        assert!(activated);
        assert_eq!(starts.get(), 1);
        Ok(())
      })
      .await
      .unwrap();
    handler
      .launch_once(&lock_dir, async { Ok(false) }, start())
      .await
      .unwrap();
    assert_eq!(starts.get(), 2);
  }

  #[test]
  fn concurrent_gui_launches_have_one_owner_per_user() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let other_user = dir.path().join("other");
    let start = std::sync::Barrier::new(2);
    let launch = || {
      start.wait();
      try_lock_gui(&user).unwrap()
    };
    let (first, second) = std::thread::scope(|scope| {
      let other = scope.spawn(launch);
      (launch(), other.join().unwrap())
    });
    assert_ne!(first.is_some(), second.is_some());
    assert!(try_lock_gui(&other_user).unwrap().is_some());
    drop((first, second));
    assert!(try_lock_gui(&user).unwrap().is_some());
  }

  #[test]
  fn gui_lock_errors_are_not_treated_as_running_instances() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    assert!(try_lock_gui(&link).is_err());
  }

  #[test]
  fn callback_command_preserves_callback_argument() {
    let command = auth_callback_command(CALLBACK);
    let args = command
      .get_args()
      .map(|argument| argument.to_str().unwrap())
      .collect::<Vec<_>>();

    assert_eq!(args, ["auth-callback", CALLBACK]);
  }

  #[test]
  fn callback_command_status_is_propagated() {
    assert!(ensure_auth_callback_succeeded(ExitStatus::from_raw(0)).is_ok());
    assert!(ensure_auth_callback_succeeded(ExitStatus::from_raw(1 << 8)).is_err());
  }

  #[test]
  fn rejects_non_callback_url() {
    assert!(parse_auth_callback("https://example.com/callback").is_err());
  }
}
