mod app;
mod cli;
mod downloader;
mod updater;
mod xembed_tray;

#[tokio::main]
async fn main() {
  cli::run()
}
