#[cfg_attr(windows, path = "cli/windows.rs")]
mod cli;

#[cfg(unix)]
mod desktop_client;
#[cfg(all(debug_assertions, unix))]
mod dev_bootstrap;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", all(test, unix)))]
mod device_anchor;
#[cfg(unix)]
mod gui_installation;

mod hip_preview;
mod hip_source;
#[cfg(target_os = "macos")]
mod macos_broker;
mod request_dispatcher;

mod attachment;
mod session_registry;
mod session_server;
mod vpn_script;
mod vpn_task;
#[cfg(windows)]
mod windows_patches;

#[cfg(windows)]
mod windows_service;

const VERSION: &str = concat!(
  env!("CARGO_PKG_VERSION"),
  " (",
  env!("GPSERVICE_GIT_COMMIT"),
  " ",
  compile_time::date_str!(),
  ")"
);

#[cfg(unix)]
fn main() {
  cli::run();
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
  match cli::run() {
    Ok(()) => std::process::ExitCode::SUCCESS,
    Err(error) => {
      eprintln!("{error:#}");
      std::process::ExitCode::FAILURE
    }
  }
}
