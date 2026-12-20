use clap::Parser;
use std::os::unix::net::UnixStream;

use anyhow::bail;
use gpapi::{
  clap::InfoLevelVerbosity,
  gui::{GuiTheme, GuiVariant, NATIVE_SHELL_SUPPORTED},
  service::transport::ipc::{self, SessionInfo},
};
use log::info;
use tokio::sync::watch;

use crate::updater::{GuiUpdater, Installer};

const VERSION: &str = concat!(
  env!("CARGO_PKG_VERSION"),
  " (",
  env!("GPGUI_HELPER_GIT_COMMIT"),
  " ",
  compile_time::date_str!(),
  ")"
);
#[derive(Parser)]
#[command(version = VERSION)]
struct Cli {
  #[arg(long, hide = true, conflicts_with = "service_ipc_on_stdin")]
  xembed_tray: bool,

  #[arg(long, help = "Use the private service socket on stdin")]
  service_ipc_on_stdin: bool,

  #[arg(long, default_value = env!("CARGO_PKG_VERSION"), help = "The version of the GUI")]
  gui_version: String,
  #[arg(long, value_enum, default_value_t = GuiVariant::Tauri)]
  gui_variant: GuiVariant,

  #[arg(long, value_enum, default_value = "system", help = "Window appearance")]
  theme: GuiTheme,

  #[command(flatten)]
  verbose: InfoLevelVerbosity,
}

impl Cli {
  fn run(&self) -> anyhow::Result<()> {
    if self.xembed_tray {
      return crate::xembed_tray::run();
    }
    if !self.service_ipc_on_stdin {
      bail!("Service IPC requires --service-ipc-on-stdin");
    }
    let (channel, info) = ipc::unix::bootstrap(gpapi::process::desktop_ipc::take_service_stdin()?)?;
    self.start(channel, info)
  }
  #[tokio::main]
  async fn start(&self, channel: UnixStream, info: SessionInfo) -> anyhow::Result<()> {
    let (session, monitor) = ipc::Lease::start(info, tokio::net::UnixStream::from_std(channel)?);
    let (tx, lease) = watch::channel(true);
    tokio::spawn(async move {
      let _ = monitor.await;
      let _ = tx.send(false);
    });
    anyhow::ensure!(
      self.gui_variant != GuiVariant::Nsh || NATIVE_SHELL_SUPPORTED,
      "Native Shell is unavailable for this platform"
    );
    let (installer, task) = Installer::start(session, lease);
    let updater = GuiUpdater::new(&self.gui_version, self.gui_variant, installer)?;
    crate::app::run(updater, task, self.theme)
  }
}

fn init_logger(cli: &Cli) {
  env_logger::builder()
    .filter_level(cli.verbose.log_level_filter())
    .init();
}

pub fn run() {
  let cli = Cli::parse();

  init_logger(&cli);
  info!("gpgui-helper started: {}", VERSION);

  if let Err(e) = cli.run() {
    eprintln!("{}", e);
    std::process::exit(1);
  }
}

#[cfg(test)]
mod tests {

  use super::*;

  #[test]
  fn theme_defaults_to_system_and_accepts_explicit_modes() {
    assert_eq!(Cli::try_parse_from(["gpgui-helper"]).unwrap().theme, GuiTheme::System);
    for (value, expected) in [
      ("system", GuiTheme::System),
      ("light", GuiTheme::Light),
      ("dark", GuiTheme::Dark),
    ] {
      assert_eq!(
        Cli::try_parse_from(["gpgui-helper", "--theme", value]).unwrap().theme,
        expected
      );
    }
    assert!(Cli::try_parse_from(["gpgui-helper", "--theme", "invalid"]).is_err());
  }
}
