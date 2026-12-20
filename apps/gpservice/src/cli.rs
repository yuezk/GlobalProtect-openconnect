use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, atomic::AtomicBool};
#[cfg(target_os = "macos")]
use std::time::Duration;

use anyhow::Context;
#[cfg(debug_assertions)]
use anyhow::bail;
use clap::Parser;
use common::paths::service_lock_file;
use gpapi::clap::InfoLevelVerbosity;
use gpapi::logger;
#[cfg(debug_assertions)]
use gpapi::utils::lock_file::dev_service_lock_file_path;
use gpapi::{
  service::vpn_state::VpnState,
  utils::{lock_file::LockFile, redact::Redaction, shutdown_signal},
};
#[cfg(target_os = "macos")]
use log::{Log, Metadata, Record};
use log::{info, warn};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::{
  request_dispatcher::RequestDispatcher, session_registry::SessionRegistry, session_server::SessionServer,
  vpn_task::VpnTask,
};

use crate::VERSION;

#[cfg(target_os = "macos")]
struct RedactingMacosLogger {
  logger: logger::MacosLogger,
  redaction: Arc<Redaction>,
}

#[cfg(target_os = "macos")]
impl Log for RedactingMacosLogger {
  fn enabled(&self, metadata: &Metadata<'_>) -> bool {
    self.logger.enabled(metadata)
  }

  fn log(&self, record: &Record<'_>) {
    if self.enabled(record.metadata()) {
      let message = self.redaction.redact_str(&record.args().to_string());
      self.logger.write(record.level(), record.target(), &message);
    }
  }

  fn flush(&self) {}
}

#[derive(Parser)]
#[command(version = VERSION, group = clap::ArgGroup::new("launch").required(true))]
struct Cli {
  #[clap(long, group = "launch")]
  desktop_ipc: bool,
  #[cfg(debug_assertions)]
  #[clap(long, group = "launch", requires_all = ["dev_uid", "dev_bootstrap_socket"])]
  dev_standalone: bool,
  #[cfg(debug_assertions)]
  #[clap(long, requires = "dev_standalone")]
  dev_uid: Option<u32>,
  #[cfg(debug_assertions)]
  #[clap(long, requires = "dev_standalone")]
  dev_bootstrap_socket: Option<PathBuf>,
  #[cfg(target_os = "macos")]
  #[clap(long, group = "launch")]
  macos_brokered: bool,
  #[command(flatten)]
  verbose: InfoLevelVerbosity,
}

impl Cli {
  #[tokio::main]
  async fn run(&mut self, desktop_socket: Option<std::os::unix::net::UnixStream>) -> anyhow::Result<()> {
    let redaction = self.init_logger();
    info!("gpservice started: {}", VERSION);

    let pid = std::process::id();
    #[cfg(debug_assertions)]
    if let (Some(path), Some(uid)) = (&self.dev_bootstrap_socket, self.dev_uid) {
      crate::dev_bootstrap::create_default_parent(path, uid)?;
      self.dev_bootstrap_socket = Some(crate::dev_bootstrap::prepare_socket_path(path, uid)?);
    }
    let _lock = LockFile::acquire(self.service_lock_file_path()?, pid)?;

    // Channel for receiving VPN state from the lifecycle actor
    let (vpn_state_tx, vpn_state_rx) = watch::channel(VpnState::Disconnected);
    let gui_restart_requested = Arc::new(AtomicBool::new(false));
    let registry = Arc::new(SessionRegistry::new(Uuid::new_v4()));
    let externally_brokered = self.externally_brokered();
    let desktop = if let Some(socket) = desktop_socket {
      anyhow::ensure!(
        nix::unistd::Uid::effective().is_root(),
        "Desktop IPC requires a privileged service"
      );
      let uid: u32 = std::env::var("PKEXEC_UID")
        .context("Desktop IPC requires a pkexec-authenticated user")?
        .parse()
        .context("Invalid pkexec user")?;
      anyhow::ensure!(uid != 0, "Desktop IPC requires a non-root user");
      anyhow::ensure!(
        nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))?.is_some(),
        "Desktop user is unavailable"
      );
      Some((tokio::net::UnixStream::from_std(socket)?, uid))
    } else {
      None
    };
    let (mut vpn_task, lifecycle) = VpnTask::new(vpn_state_tx, externally_brokered, Arc::clone(&registry));
    let dispatcher = Arc::new(RequestDispatcher::new(
      lifecycle.clone(),
      Arc::clone(&gui_restart_requested),
      Arc::clone(&redaction),
      !externally_brokered,
      externally_brokered,
    ));
    #[cfg(target_os = "macos")]
    let idle_vpn_state_rx = vpn_state_rx.clone();
    let session_server = SessionServer::new(
      env!("CARGO_PKG_VERSION"),
      Arc::clone(&registry),
      dispatcher,
      vpn_state_rx,
    );

    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(4);
    let shutdown_tx_clone = shutdown_tx.clone();
    let vpn_task_cancel_token = vpn_task.cancel_token();
    let server_token = session_server.cancel_token();

    #[cfg(target_os = "macos")]
    let (broker_ready_tx, broker_ready_rx) = tokio::sync::oneshot::channel();

    #[cfg(target_os = "macos")]
    if externally_brokered {
      let broker_server = crate::macos_broker::BrokerServer::new(session_server.context());
      let broker_token = server_token.clone();
      let broker_shutdown = shutdown_tx.clone();
      tokio::spawn(async move {
        if let Err(err) = broker_server.start(broker_token, broker_ready_tx).await {
          warn!("Broker listener stopped: {err}");
          let _ = broker_shutdown.send(()).await;
        }
      });

      let idle_registry = Arc::clone(&registry);
      let idle_shutdown = shutdown_tx.clone();
      let idle_token = server_token.clone();
      tokio::spawn(async move {
        wait_for_brokered_idle(idle_vpn_state_rx, idle_registry, idle_token).await;
        let _ = idle_shutdown.send(()).await;
      });
    }

    #[cfg(debug_assertions)]
    let native_listener = if self.dev_standalone {
      let Some(dev_bootstrap_socket) = self.dev_bootstrap_socket.clone() else {
        bail!("--dev-bootstrap-socket is required with --dev-standalone");
      };
      let Some(dev_uid) = self.dev_uid else {
        bail!("--dev-uid is required with --dev-standalone");
      };
      Some(crate::dev_bootstrap::DevBootstrap::new(
        dev_bootstrap_socket,
        dev_uid,
        session_server.context(),
      ))
    } else {
      None
    };

    #[cfg(unix)]
    {
      let lifecycle = lifecycle.clone();
      let session_ctx = session_server.context();

      tokio::spawn(async move { signals::handle_signals(lifecycle, session_ctx).await });
    }

    if let Some((_, uid)) = &desktop {
      crate::desktop_client::listen_activation(session_server.context(), *uid, server_token.clone())?;
    }
    let desktop_ctx = session_server.context();
    let desktop_cancel = server_token.clone();
    let shutdown_token = server_token.clone();
    let vpn_task_handle = tokio::spawn(async move { vpn_task.start(server_token).await });
    let session_server_handle = tokio::spawn(async move {
      #[cfg(debug_assertions)]
      if let Some(listener) = native_listener {
        return session_server.start_native(shutdown_tx_clone, listener).await;
      }
      session_server.start(shutdown_tx_clone).await
    });

    #[cfg(target_os = "macos")]
    if externally_brokered {
      broker_ready_rx.await.context("Broker listener failed to start")?;
      report_broker_readiness(&mut std::io::stdout().lock())?;
    }
    let desktop_client_handle = if let Some((channel, desktop_uid)) = desktop {
      Some(tokio::spawn(async move {
        if let Err(err) =
          crate::desktop_client::serve(channel, desktop_ctx, desktop_uid, gui_restart_requested, desktop_cancel).await
        {
          warn!("Desktop control channel ended: {err}");
        }
        let _ = shutdown_tx.send(()).await;
      }))
    } else {
      info!("Running with an externally launched GUI");
      None
    };

    tokio::select! {
      _ = shutdown_signal() => {
        info!("Shutdown signal received");
      }
      _ = shutdown_rx.recv() => {
        info!("Shutdown request received, shutting down");
      }
    }

    vpn_task_cancel_token.cancel();
    shutdown_token.cancel();
    let _ = tokio::join!(vpn_task_handle, session_server_handle);
    if let Some(handle) = desktop_client_handle {
      let _ = handle.await;
    }

    info!("gpservice stopped");

    Ok(())
  }

  fn externally_brokered(&self) -> bool {
    #[cfg(target_os = "macos")]
    return self.macos_brokered;

    #[cfg(not(target_os = "macos"))]
    false
  }

  fn service_lock_file_path(&self) -> anyhow::Result<PathBuf> {
    #[cfg(debug_assertions)]
    if self.dev_standalone {
      let socket = self
        .dev_bootstrap_socket
        .as_ref()
        .context("--dev-bootstrap-socket is required with --dev-standalone")?;
      return Ok(dev_service_lock_file_path(socket));
    }

    Ok(service_lock_file())
  }

  fn init_logger(&self) -> Arc<Redaction> {
    let redaction = Arc::new(Redaction::new());
    let level = self.verbose.log_level_filter().to_level().unwrap_or(log::Level::Info);

    #[cfg(target_os = "macos")]
    if logger::macos_unified_log_enabled() {
      logger::init_with_logger(
        level,
        RedactingMacosLogger {
          logger: logger::MacosLogger::new("com.yuezk.gpgui", "gpservice"),
          redaction: Arc::clone(&redaction),
        },
      );
      return redaction;
    }

    let redaction_clone = Arc::clone(&redaction);

    let inner_logger = env_logger::builder()
      // Set the log level to the Trace level, the logs will be filtered
      .filter_level(log::LevelFilter::Trace)
      .format(move |buf, record| {
        let timestamp = buf.timestamp();
        writeln!(
          buf,
          "[{} {:<5} {}] {}",
          timestamp,
          record.level(),
          record.module_path().unwrap_or_default(),
          redaction_clone.redact_str(&record.args().to_string())
        )
      })
      .build();

    logger::init_with_logger(level, inner_logger);

    redaction
  }
}

#[cfg(target_os = "macos")]
async fn wait_for_brokered_idle(
  mut vpn_state_rx: watch::Receiver<VpnState>,
  registry: Arc<SessionRegistry>,
  cancel: tokio_util::sync::CancellationToken,
) {
  const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
  const CHECK_INTERVAL: Duration = Duration::from_secs(1);

  let mut idle_since = None;
  let mut interval = tokio::time::interval(CHECK_INTERVAL);
  loop {
    tokio::select! {
      _ = cancel.cancelled() => return,
      _ = vpn_state_rx.changed() => {},
      _ = interval.tick() => {},
    }

    let idle = matches!(
      *vpn_state_rx.borrow(),
      VpnState::Disconnected | VpnState::UnexpectedDisconnect { .. } | VpnState::Failed(_)
    ) && registry.is_empty();
    if !idle {
      idle_since = None;
      continue;
    }

    let started = idle_since.get_or_insert_with(tokio::time::Instant::now);
    if started.elapsed() >= IDLE_TIMEOUT {
      info!("Brokered service idle timeout reached");
      return;
    }
  }
}

#[cfg(unix)]
mod signals {
  use std::sync::Arc;

  use log::{info, warn};

  use crate::session_server::SessionServerContext;
  use crate::vpn_task::LifecycleHandle;

  const DISCONNECTED_PID_FILE: &str = "/tmp/gpservice_disconnected.pid";

  pub async fn handle_signals(lifecycle: LifecycleHandle, session_ctx: Arc<SessionServerContext>) {
    use gpapi::service::event::ProtocolEvent;
    use tokio::signal::unix::{Signal, SignalKind, signal};

    let (mut user_sig1, mut user_sig2) = match || -> anyhow::Result<(Signal, Signal)> {
      let user_sig1 = signal(SignalKind::user_defined1())?;
      let user_sig2 = signal(SignalKind::user_defined2())?;
      Ok((user_sig1, user_sig2))
    }() {
      Ok(signals) => signals,
      Err(err) => {
        warn!("Failed to create signal: {}", err);
        return;
      }
    };

    loop {
      tokio::select! {
        _ = user_sig1.recv() => {
          info!("Received SIGUSR1 signal");
          if lifecycle.disconnect_and_wait().await {
            // Write the PID to a dedicated file to indicate that the VPN task is disconnected via SIGUSR1
            let pid = std::process::id();
            if let Err(err) = tokio::fs::write(DISCONNECTED_PID_FILE, pid.to_string()).await {
              warn!("Failed to write PID to file: {}", err);
            }
          }
        }
        _ = user_sig2.recv() => {
          info!("Received SIGUSR2 signal");
          session_ctx.send_event(ProtocolEvent::ResumeConnection).await;
        }
      }
    }
  }
}

pub fn run() {
  if let Err(error) = start() {
    eprintln!("Error: {error:#}");
    std::process::exit(1);
  }
}

fn start() -> anyhow::Result<()> {
  let mut cli = Cli::parse();
  let socket = if cli.desktop_ipc {
    let socket = gpapi::process::desktop_ipc::take_stdin()?;
    socket.set_nonblocking(true)?;
    Some(socket)
  } else {
    None
  };
  cli.run(socket)
}

#[cfg(target_os = "macos")]
fn report_broker_readiness(output: &mut impl std::io::Write) -> std::io::Result<()> {
  output.write_all(b"GP_CONNECT_SERVICE_READY\n")?;
  output.flush()
}

#[cfg(all(test, target_os = "macos"))]
mod readiness_tests {
  use super::*;

  #[test]
  fn readiness_signal_is_exact_and_flushed() {
    #[derive(Default)]
    struct Output {
      data: Vec<u8>,
      flushed: bool,
    }
    impl std::io::Write for Output {
      fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.data.extend_from_slice(data);
        Ok(data.len())
      }
      fn flush(&mut self) -> std::io::Result<()> {
        self.flushed = true;
        Ok(())
      }
    }
    let mut output = Output::default();
    report_broker_readiness(&mut output).unwrap();
    assert_eq!(output.data, b"GP_CONNECT_SERVICE_READY\n");
    assert!(output.flushed);
  }
}

#[test]
fn requires_a_launch_mode() {
  assert_eq!(
    Cli::try_parse_from(["gpservice"]).err().unwrap().kind(),
    clap::error::ErrorKind::MissingRequiredArgument
  );
  assert!(Cli::try_parse_from(["gpservice", "--desktop-ipc"]).is_ok());
}
