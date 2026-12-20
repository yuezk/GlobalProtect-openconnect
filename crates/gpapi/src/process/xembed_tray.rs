//! Private protocol between the desktop and its GTK 3 tray helper.
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU32, process::Command};

pub const OPTION: &str = "--xembed-tray";

pub fn command() -> Command {
  let mut command = Command::new(common::binary_paths::gpgui_helper());
  command.arg(OPTION).env("GDK_BACKEND", "x11");
  command
}

#[derive(Serialize, Deserialize)]
pub enum Request {
  Frame {
    png: Vec<u8>,
    tooltip: String,
    menu: Vec<MenuEntry>,
    // Only send structured actions when the GUI can read them.
    #[serde(default)]
    include_timestamp: bool,
  },
  Icon(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActionEvent {
  Click { id: String, timestamp: Option<NonZeroU32> },
  Id(String),
}

#[derive(Serialize, Deserialize)]
pub enum MenuEntry {
  Label(String),
  Action {
    id: String,
    label: String,
    enabled: bool,
    checked: Option<bool>,
  },
  Submenu {
    label: String,
    enabled: bool,
    items: Vec<MenuEntry>,
  },
  Separator,
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::gui::DesktopActivation;

  #[test]
  fn older_gui_frames_do_not_enable_structured_actions() {
    let request = serde_json::from_str::<Request>(r#"{"Frame":{"png":[],"tooltip":"GP Connect","menu":[]}}"#).unwrap();
    assert!(matches!(
      request,
      Request::Frame {
        include_timestamp: false,
        ..
      }
    ));
  }

  #[test]
  fn accepts_tray_actions_from_older_and_current_helpers() {
    let old_action = serde_json::from_str::<ActionEvent>(r#""gp-connect-open""#).unwrap();
    assert!(matches!(old_action, ActionEvent::Id(id) if id == "gp-connect-open"));

    let new_action = ActionEvent::Click {
      id: "gp-connect-open".into(),
      timestamp: NonZeroU32::new(4210),
    };
    let encoded = serde_json::to_string(&new_action).unwrap();
    let ActionEvent::Click { id, timestamp } = serde_json::from_str(&encoded).unwrap() else {
      panic!("structured tray action should retain its timestamp");
    };
    assert_eq!(id, "gp-connect-open");
    let activation = DesktopActivation::from_x11_timestamp(timestamp.unwrap());
    assert_eq!(activation.x11_timestamp(), Some(4210));
    assert!(activation.startup_id().is_none());
    assert!(activation.wayland_token().is_none());
  }
}
