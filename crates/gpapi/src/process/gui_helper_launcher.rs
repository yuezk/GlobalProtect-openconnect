use std::{collections::HashMap, path::PathBuf};

use common::binary_paths;
use log::info;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::desktop_launcher::ChildChannels;

pub struct GuiHelperLauncher<'a> {
  program: PathBuf,
  envs: Option<&'a HashMap<String, String>>,
  channels: &'a ChildChannels,
  gui_version: Option<&'a str>,
  variant: crate::gui::GuiVariant,
  theme: crate::gui::GuiTheme,
}

impl<'a> GuiHelperLauncher<'a> {
  pub fn new(channels: &'a ChildChannels) -> Self {
    Self {
      program: binary_paths::gpgui_helper(),
      envs: None,
      channels,
      gui_version: None,
      variant: crate::gui::GuiVariant::Tauri,
      theme: crate::gui::GuiTheme::System,
    }
  }

  pub fn envs(mut self, envs: Option<&'a HashMap<String, String>>) -> Self {
    self.envs = envs;
    self
  }

  pub fn gui_version(mut self, version: Option<&'a str>) -> Self {
    self.gui_version = version;
    self
  }

  pub fn variant(mut self, variant: crate::gui::GuiVariant) -> Self {
    self.variant = variant;
    self
  }

  pub fn theme(mut self, theme: crate::gui::GuiTheme) -> Self {
    self.theme = theme;
    self
  }

  pub async fn launch(&self, cancellation: &CancellationToken) -> anyhow::Result<()> {
    let mut cmd = Command::new(&self.program);

    if let Some(envs) = self.envs {
      cmd.env_clear();
      cmd.envs(envs);
    }

    cmd.arg("--service-ipc-on-stdin");
    if self.variant == crate::gui::GuiVariant::Nsh {
      cmd.arg("--gui-variant").arg("nsh");
    }

    if let Some(gui_version) = self.gui_version {
      cmd.arg("--gui-version").arg(gui_version);
    }
    if self.theme != crate::gui::GuiTheme::System {
      cmd.arg("--theme").arg(self.theme.as_str());
    }

    info!("Launching gpgui-helper");
    anyhow::ensure!(
      uzers::get_effective_uid() != 0,
      "The desktop GUI must not be launched by root"
    );
    super::desktop_child::launch_desktop_child(
      "gpgui-helper",
      cmd.into_std(),
      self.envs,
      self.channels,
      cancellation,
      None,
    )
    .await?;
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::process::rendering_recovery::RenderingCrash;
  use std::{fs, os::unix::fs::PermissionsExt};

  fn fixture(dir: &tempfile::TempDir, _channels: &ChildChannels, body: &str) -> PathBuf {
    let path = dir.path().join("helper");
    fs::write(&path, format!("#!/bin/sh\ntest -S /dev/stdin || exit 1\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
  }

  #[tokio::test]
  async fn forwards_explicit_themes_and_leaves_initial_downloads_on_system() {
    use crate::gui::{GuiTheme, GuiVariant};
    let dir = tempfile::TempDir::new().unwrap();
    let channels = crate::process::desktop_launcher::test_channels();
    let captured = dir.path().join("arguments");
    for variant in [GuiVariant::Tauri, GuiVariant::Nsh] {
      for theme in [GuiTheme::System, GuiTheme::Light, GuiTheme::Dark] {
        let mut launcher = GuiHelperLauncher::new(&channels)
          .variant(variant)
          .gui_version(Some("test"))
          .theme(theme);
        launcher.program = fixture(
          &dir,
          &channels,
          &format!("printf '%s\\n' \"$@\" > '{}'", captured.display()),
        );
        launcher.launch(&CancellationToken::new()).await.unwrap();
        let mut expected = vec!["--service-ipc-on-stdin"];
        if variant == GuiVariant::Nsh {
          expected.extend(["--gui-variant", "nsh"]);
        }
        expected.extend(["--gui-version", "test"]);
        if theme != GuiTheme::System {
          expected.extend(["--theme", theme.as_str()]);
        }
        assert_eq!(
          std::fs::read_to_string(&captured).unwrap().lines().collect::<Vec<_>>(),
          expected
        );
      }
    }
  }

  #[tokio::test]
  async fn propagates_helper_failure_and_preserves_stderr_in_desktop_log() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut channels = crate::process::desktop_launcher::test_channels();
    let path = fixture(&dir, &channels, "printf 'download failed\\n' >&2; exit 23");
    let log = dir.path().join("desktop.log");
    let writer = super::super::desktop_log::DesktopLog::start(log.to_str().unwrap()).unwrap();
    channels.log = Some(writer.stream.try_clone().unwrap());
    let launcher = GuiHelperLauncher {
      program: path,
      envs: None,
      channels: &channels,
      gui_version: None,
      variant: crate::gui::GuiVariant::Tauri,
      theme: crate::gui::GuiTheme::System,
    };
    let error = launcher.launch(&CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("gpgui-helper exited with"), "{error:#}");
    assert!(error.to_string().contains("23"));
    drop(channels);
    writer.finish().await.unwrap();
    assert_eq!(fs::read_to_string(log).unwrap(), "download failed\n");
  }

  #[tokio::test]
  async fn recognizes_helper_rendering_crash_and_respects_explicit_override() {
    let dir = tempfile::TempDir::new().unwrap();
    let channels = crate::process::desktop_launcher::test_channels();
    let path = fixture(
      &dir,
      &channels,
      "printf '(gpgui-helper:42): Gdk-Message: 12:00:00: Error 71 (Protocol error) dispatching to Wayland display.\\n' >&2; exit 1",
    );
    let mut envs = HashMap::from([("WAYLAND_DISPLAY".into(), "wayland-0".into())]);
    for override_value in [None, Some(""), Some("0"), Some("1")] {
      if let Some(value) = override_value {
        envs.insert("WEBKIT_DISABLE_DMABUF_RENDERER".into(), value.into());
      }
      let launcher = GuiHelperLauncher {
        program: path.clone(),
        envs: Some(&envs),
        channels: &channels,
        gui_version: None,
        variant: crate::gui::GuiVariant::Tauri,
        theme: crate::gui::GuiTheme::System,
      };
      let error = launcher.launch(&CancellationToken::new()).await.unwrap_err();
      let eligible =
        cfg!(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")) && override_value.is_none();
      assert_eq!(error.downcast_ref::<RenderingCrash>().is_some(), eligible, "{error:#}");
    }
  }

  #[tokio::test]
  async fn cancellation_joins_helper_before_returning() {
    let dir = tempfile::TempDir::new().unwrap();
    let channels = crate::process::desktop_launcher::test_channels();
    let pid_file = dir.path().join("pid");
    let body = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
    let path = fixture(&dir, &channels, &body);
    let envs = HashMap::new();
    let launcher = GuiHelperLauncher {
      program: path,
      envs: Some(&envs),
      channels: &channels,
      gui_version: None,
      variant: crate::gui::GuiVariant::Tauri,
      theme: crate::gui::GuiTheme::System,
    };
    let cancellation = CancellationToken::new();
    let attempt = launcher.launch(&cancellation);
    tokio::pin!(attempt);
    tokio::select! {
      result = &mut attempt => panic!("helper exited early: {result:?}"),
      _ = async { while !pid_file.exists() { tokio::time::sleep(std::time::Duration::from_millis(10)).await; } } => {}
    }
    cancellation.cancel();
    assert!(attempt.await.is_err());
    let pid: i32 = fs::read_to_string(pid_file).unwrap().trim().parse().unwrap();
    assert_eq!(
      nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
      Err(nix::errno::Errno::ESRCH)
    );
  }
}
