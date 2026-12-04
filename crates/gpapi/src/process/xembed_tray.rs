//! Private protocol between the desktop and its GTK 3 tray helper.
use serde::{Deserialize, Serialize};
use std::process::Command;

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
  },
  Icon(Vec<u8>),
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
