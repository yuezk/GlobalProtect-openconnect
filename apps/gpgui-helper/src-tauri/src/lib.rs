pub(crate) mod app;
pub(crate) mod downloader;
pub(crate) mod updater;

pub mod cli;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
mod xembed_tray;
