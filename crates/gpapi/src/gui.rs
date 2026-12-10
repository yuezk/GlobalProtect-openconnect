//! Desktop GUI selection shared by launchers, installers and settings.
use serde::{Deserialize, Serialize};
use specta::Type;
use std::{num::NonZeroU32, path::PathBuf};

/// The desktop activation context for a single open request.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopActivation {
  startup_id: Option<String>,
  wayland_token: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  x11_timestamp: Option<NonZeroU32>,
}

impl std::fmt::Debug for DesktopActivation {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("DesktopActivation").finish_non_exhaustive()
  }
}

impl DesktopActivation {
  /// A tray host supplies the activation ID for the display server handling its click.
  pub fn from_tray_token(token: String) -> Self {
    Self {
      startup_id: Some(token),
      wayland_token: None,
      x11_timestamp: None,
    }
  }

  pub fn from_x11_timestamp(timestamp: NonZeroU32) -> Self {
    Self {
      startup_id: None,
      wayland_token: None,
      x11_timestamp: Some(timestamp),
    }
  }

  pub(crate) fn from_environment() -> Option<Self> {
    let activation = Self {
      startup_id: std::env::var("DESKTOP_STARTUP_ID").ok(),
      wayland_token: std::env::var("XDG_ACTIVATION_TOKEN").ok(),
      x11_timestamp: None,
    };
    (activation.startup_id.is_some() || activation.wayland_token.is_some()).then_some(activation)
  }

  pub fn startup_id(&self) -> Option<&str> {
    self
      .startup_id
      .as_deref()
      .filter(|id| !id.is_empty() && !id.contains('\0'))
  }

  pub fn wayland_token(&self) -> Option<&str> {
    // Older Wayland launchers pass the token in DESKTOP_STARTUP_ID.
    self
      .wayland_token
      .as_deref()
      .filter(|token| !token.is_empty() && !token.contains('\0'))
      .or_else(|| self.startup_id())
  }

  pub fn x11_timestamp(&self) -> Option<u32> {
    if let Some(timestamp) = self.x11_timestamp {
      return Some(timestamp.get());
    }
    self
      .startup_id()?
      .rsplit_once("_TIME")?
      .1
      .parse()
      .ok()
      .filter(|time| *time != 0)
  }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum GuiVariant {
  #[default]
  Tauri,
  Nsh,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum GuiTheme {
  #[default]
  System,
  Light,
  Dark,
}

impl GuiTheme {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::System => "system",
      Self::Light => "light",
      Self::Dark => "dark",
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct GuiSwitchRequest {
  pub variant: GuiVariant,
  /// Permit a download only after the user accepts the confirmation dialog.
  pub allow_download: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "kebab-case")]
pub enum GuiSwitchOutcome {
  Switched,
  DownloadRequired,
}

impl GuiVariant {
  pub fn binary_name(self) -> &'static str {
    match self {
      Self::Tauri => "gpgui",
      Self::Nsh => "gpgui-nsh",
    }
  }

  pub fn update_target(self) -> PathBuf {
    let target = common::binary_paths::gpgui_update_target();
    match self {
      Self::Tauri => target,
      Self::Nsh => target.with_file_name(self.binary_name()),
    }
  }

  pub fn primary(self) -> PathBuf {
    match self {
      Self::Tauri => common::binary_paths::gpgui(),
      Self::Nsh => common::binary_paths::gpgui().with_file_name(self.binary_name()),
    }
  }
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
fn preference_path(name: &str) -> anyhow::Result<PathBuf> {
  let dirs = directories::ProjectDirs::from("com.yuezk", "GlobalProtect-openconnect", "gpclient")
    .ok_or_else(|| anyhow::anyhow!("Failed to locate GUI preference directory"))?;
  Ok(dirs.config_dir().join(name))
}

pub const NATIVE_SHELL_SUPPORTED: bool = cfg!(all(
  target_os = "linux",
  any(target_arch = "x86_64", target_arch = "aarch64"),
  any(target_env = "gnu", target_env = "musl")
));

#[cfg(target_os = "linux")]
pub(crate) fn saved_preference() -> anyhow::Result<Option<GuiVariant>> {
  match std::fs::read_to_string(preference_path("gui")?) {
    Ok(value) => match value.trim() {
      "gpgui" => Ok(Some(GuiVariant::Tauri)),
      "gpgui-nsh" => Ok(Some(GuiVariant::Nsh)),
      _ => anyhow::bail!("Invalid GUI preference"),
    },
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error.into()),
  }
}

#[cfg(target_os = "linux")]
pub fn save_preference(variant: GuiVariant) -> anyhow::Result<()> {
  save_launch_preference("gui", variant.binary_name())
}

pub const COMPATIBILITY_GRAPHICS_SUPPORTED: bool =
  cfg!(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"));

pub const FORCE_SHARED_MEMORY: &str = "WEBKIT_DMABUF_RENDERER_FORCE_SHM";

const COMPATIBILITY_GRAPHICS: &str = "compatibility-graphics";

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
fn preference_path(_: &str) -> anyhow::Result<PathBuf> {
  anyhow::bail!("Compatibility graphics is unavailable")
}

pub fn compatibility_graphics_enabled() -> bool {
  COMPATIBILITY_GRAPHICS_SUPPORTED && preference_path(COMPATIBILITY_GRAPHICS).is_ok_and(|path| path.is_file())
}

pub fn set_compatibility_graphics(enabled: bool) -> anyhow::Result<()> {
  anyhow::ensure!(
    COMPATIBILITY_GRAPHICS_SUPPORTED,
    "Compatibility graphics is unavailable"
  );
  if enabled {
    return save_launch_preference(COMPATIBILITY_GRAPHICS, "enabled");
  }
  match std::fs::remove_file(preference_path(COMPATIBILITY_GRAPHICS)?) {
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
    result => result.map_err(Into::into),
  }
}

fn save_launch_preference(name: &str, value: &str) -> anyhow::Result<()> {
  use std::io::Write;
  let path = preference_path(name)?;
  let directory = path.parent().unwrap();
  std::fs::create_dir_all(directory)?;
  let mut file = tempfile::NamedTempFile::new_in(directory)?;
  writeln!(file, "{value}")?;
  file.persist(path)?;
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn nsh_selection_keeps_both_launch_and_upgrade_paths_on_nsh() {
    let variant = GuiVariant::Nsh;
    assert_eq!(variant.primary().file_name().unwrap(), "gpgui-nsh");
    assert_eq!(variant.update_target().file_name().unwrap(), "gpgui-nsh");
    assert_eq!(
      variant.update_target().parent(),
      GuiVariant::Tauri.update_target().parent()
    );
    assert_eq!(serde_json::to_string(&variant).unwrap(), "\"nsh\"");
  }
}
