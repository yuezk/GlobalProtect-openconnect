#[cfg(unix)]
use std::{
  path::{Path, PathBuf},
  str::FromStr,
};

#[cfg(unix)]
use anyhow::bail;
use clap::{Parser, Subcommand};
use gpapi::{
  clap::{Args, InfoLevelVerbosity, handle_error},
  log_format::{LogFormat, write_json_record},
};
use log::info;
#[cfg(unix)]
use sysinfo::{Pid, System};
#[cfg(unix)]
use tokio::fs;

#[cfg(unix)]
use crate::{
  GP_CLIENT_LOCK_FILE,
  diagnostics::DiagnosticsArgs,
  disconnect::{DisconnectArgs, DisconnectHandler},
  launch_gui::{LaunchGuiArgs, LaunchGuiHandler},
};
use crate::{
  connect::{ConnectArgs, ConnectHandler},
  hip::{HipArgs, HipHandler},
};

const VERSION: &str = concat!(
  env!("CARGO_PKG_VERSION"),
  " (",
  env!("GPCLIENT_GIT_COMMIT"),
  " ",
  compile_time::date_str!(),
  ")"
);

pub(crate) struct SharedArgs<'a> {
  pub(crate) ignore_tls_errors: bool,
  #[cfg(unix)]
  pub(crate) lock_file: &'a Path,
  #[cfg(windows)]
  pub(crate) system_tunnel: std::cell::RefCell<Option<gpvpnc::windows::SystemTunnel>>,
  pub(crate) verbose: &'a InfoLevelVerbosity,
  pub(crate) log_format: LogFormat,
}

#[derive(Subcommand)]
enum CliCommand {
  #[command(about = "Connect to a portal server")]
  Connect(Box<ConnectArgs>),
  #[cfg(unix)]
  #[command(about = "Disconnect from the server")]
  Disconnect(DisconnectArgs),
  #[cfg(unix)]
  #[command(about = "Launch the GUI")]
  LaunchGui(LaunchGuiArgs),
  #[command(about = "Generate HIP report")]
  Hip(HipArgs),
  #[cfg(unix)]
  #[command(about = "Collect system diagnostics for a bug report without connecting to a VPN")]
  Diagnostics(DiagnosticsArgs),
  #[command(hide = true)]
  DetectInternalHost {
    #[arg(long)]
    address: std::net::IpAddr,
    #[arg(long)]
    hostname: String,
  },
  #[command(hide = true)]
  ResolveGateway {
    host: String,
    #[arg(long, default_value_t = 443)]
    port: u16,
    #[arg(long)]
    disable_ipv6: bool,
  },
}

#[derive(Parser)]
#[command(
  version = VERSION,
  author,
  about = "The GlobalProtect VPN client, based on OpenConnect, supports the SSO authentication method.",
  help_template = "\
{before-help}{name} {version}
{author}

{about}

{usage-heading} {usage}

{all-args}{after-help}

See 'gpclient help <command>' for more information on a specific command.
"
)]
struct Cli {
  #[command(subcommand)]
  command: CliCommand,

  #[cfg(all(unix, not(target_os = "macos")))]
  #[arg(long, hide = true)]
  fix_openssl: bool,
  #[arg(long, help = "Ignore the TLS errors")]
  ignore_tls_errors: bool,
  #[cfg(unix)]
  #[arg(
    long,
    global = true,
    default_value = GP_CLIENT_LOCK_FILE,
    help = "Path to the gpclient PID lock file"
  )]
  lock_file: PathBuf,

  #[cfg(unix)]
  #[arg(long, hide = true, global = true)]
  background_worker_fd: Option<i32>,

  #[arg(
    long,
    value_enum,
    default_value_t = LogFormat::Text,
    help = "Log output format. JSON is intended for non-interactive consumers; interactive prompts remain text."
  )]
  log_format: LogFormat,

  #[command(flatten)]
  verbose: InfoLevelVerbosity,
}

impl Args for Cli {
  fn ignore_tls_errors(&self) -> bool {
    self.ignore_tls_errors
  }

  fn log_format(&self) -> LogFormat {
    self.log_format
  }
}

impl Cli {
  #[cfg(unix)]
  fn can_run_alongside_client(&self) -> bool {
    match &self.command {
      CliCommand::Connect(_) => false,
      CliCommand::LaunchGui(args) => args.is_auth_callback(),
      _ => true,
    }
  }

  #[cfg(unix)]
  async fn is_running(&self) -> bool {
    let Ok(c) = fs::read_to_string(&self.lock_file).await else {
      return false;
    };

    let Ok(pid) = Pid::from_str(c.trim()) else {
      return false;
    };

    let s = System::new_all();
    let Some(p) = s.process(pid) else {
      return false;
    };

    p.exe()
      .map(|exe| exe.to_string_lossy().contains("gpclient"))
      .unwrap_or(false)
  }

  async fn run(&self) -> anyhow::Result<()> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if self.fix_openssl
      && !(matches!(&self.command, CliCommand::Connect(args) if args.background) && self.background_worker_fd.is_none())
    {
      log::warn!("--fix-openssl is deprecated and has no effect. It will be removed in a future release.");
    }

    #[cfg(unix)]
    let background_worker = {
      if let CliCommand::Connect(args) = &self.command {
        if args.dashboard {
          crate::dashboard::validate(self.log_format)?;
        }
      }
      if self.background_worker_fd.is_some() && !matches!(&self.command, CliCommand::Connect(args) if args.background) {
        bail!("Background worker requires connect --background");
      }
      if let CliCommand::Diagnostics(args) = &self.command {
        return args.run(VERSION).await;
      }

      // check if an instance is running
      if !self.can_run_alongside_client() && self.is_running().await {
        bail!("Another instance of the client is already running");
      }

      if let CliCommand::Connect(args) = &self.command {
        if args.background {
          let log_file = args
            .log_file
            .as_deref()
            .unwrap_or_else(|| Path::new("/var/log/gpclient.log"));
          match self.background_worker_fd {
            Some(fd) => Some(crate::background::BackgroundWorker::new(fd, log_file)?),
            None => return crate::background::start(log_file, self.log_format).await,
          }
        } else {
          None
        }
      } else {
        None
      }
    };
    #[cfg(windows)]
    let system_tunnel = match &self.command {
      CliCommand::Connect(args) if !args.cookie_only => {
        anyhow::ensure!(
          gpapi::windows::is_elevated()?,
          "Run gpclient connect from an administrator terminal"
        );
        Some(gpvpnc::windows::SystemTunnel::acquire()?)
      }
      _ => None,
    };

    let shared_args = SharedArgs {
      ignore_tls_errors: self.ignore_tls_errors,
      #[cfg(unix)]
      lock_file: &self.lock_file,
      #[cfg(windows)]
      system_tunnel: system_tunnel.into(),
      verbose: &self.verbose,
      log_format: self.log_format,
    };

    if self.ignore_tls_errors {
      info!("TLS errors will be ignored");
    }

    match &self.command {
      CliCommand::Connect(args) => {
        let handler = ConnectHandler::new(args, &shared_args);
        #[cfg(unix)]
        let handler = handler.with_background(background_worker);
        handler.handle().await
      }
      #[cfg(unix)]
      CliCommand::Disconnect(args) => DisconnectHandler::new(args, shared_args.lock_file).handle().await,
      #[cfg(unix)]
      CliCommand::LaunchGui(args) => LaunchGuiHandler::new(args).handle().await,
      CliCommand::Hip(args) => HipHandler::new(args).handle().await,
      #[cfg(unix)]
      CliCommand::Diagnostics(_) => unreachable!("diagnostics is dispatched before VPN setup"),
      CliCommand::DetectInternalHost { address, hostname } => {
        let internal = gpapi::session::desktop::network::native::detect_in_helper(*address, hostname)?;
        println!("{}", serde_json::to_string(&internal)?);
        Ok(())
      }
      CliCommand::ResolveGateway {
        host,
        port,
        disable_ipv6,
      } => {
        let addresses = gpapi::session::desktop::network::native::lookup_in_helper(host, *port, *disable_ipv6)?;
        println!("{}", serde_json::to_string(&addresses)?);
        Ok(())
      }
    }
  }
}

fn build_logger(cli: &Cli) -> env_logger::Builder {
  let mut builder = env_logger::builder();
  builder.filter_level(cli.verbose.log_level_filter());

  // Text is env_logger's own format, so leave it untouched rather than
  // reimplementing it.
  if cli.log_format == LogFormat::Json {
    builder.format(write_json_record);
  }

  builder
}

fn initialize_logger(cli: &Cli) {
  #[cfg(unix)]
  if matches!(&cli.command, CliCommand::Connect(args) if args.dashboard) {
    let logger = build_logger(cli).build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(crate::dashboard::NoticeLogger::new(logger))).expect("failed to initialize logger");
    return;
  }
  build_logger(cli).init();
}

pub(crate) async fn run() {
  let cli = Cli::parse();
  initialize_logger(&cli);
  info!("gpclient started: {}", VERSION);

  if let Err(err) = cli.run().await {
    handle_error(err, &cli);
    std::process::exit(1);
  }
}

#[cfg(all(test, unix))]
mod tests {
  use std::{
    io::Write,
    sync::{Arc, Mutex},
  };

  use log::Log;

  use super::*;

  #[test]
  fn background_worker_option_precedes_user_option_terminator() {
    let cli = Cli::try_parse_from([
      "gpclient",
      "--background-worker-fd",
      "3",
      "connect",
      "--background",
      "--",
      "portal.example.com",
    ])
    .unwrap();
    assert_eq!(cli.background_worker_fd, Some(3));
    assert!(matches!(cli.command, CliCommand::Connect(args) if args.background));
  }

  #[test]
  fn background_mode_rejects_cookie_only_and_requires_background_for_log_file() {
    assert!(
      Cli::try_parse_from([
        "gpclient",
        "connect",
        "portal.example.com",
        "--background",
        "--cookie-only"
      ])
      .is_err()
    );
    assert!(Cli::try_parse_from(["gpclient", "connect", "portal.example.com", "--log-file", "/tmp/gp.log"]).is_err());
    assert!(
      Cli::try_parse_from([
        "gpclient",
        "connect",
        "portal.example.com",
        "--background",
        "--passwd-on-stdin"
      ])
      .is_ok()
    );
  }

  #[test]
  fn dashboard_is_opt_in_and_conflicts_with_noninteractive_connection_modes() {
    for option in ["--background", "--cookie-only"] {
      assert!(Cli::try_parse_from(["gpclient", "connect", "portal.example.com", "--dashboard", option]).is_err());
    }
    assert!(Cli::try_parse_from(["gpclient", "connect", "portal.example.com", "--stats"]).is_err());
    let cli = Cli::try_parse_from([
      "gpclient",
      "connect",
      "portal.example.com",
      "--dashboard",
      "--cookie-on-stdin",
    ])
    .unwrap();
    assert!(matches!(cli.command, CliCommand::Connect(args) if args.dashboard));
    let cli = Cli::try_parse_from(["gpclient", "connect", "portal.example.com"]).unwrap();
    assert!(matches!(cli.command, CliCommand::Connect(args) if !args.dashboard));
    assert!(
      crate::dashboard::validate(LogFormat::Json)
        .unwrap_err()
        .to_string()
        .contains("--log-format json")
    );
  }

  #[test]
  fn deprecated_openssl_option_remains_supported_but_hidden() {
    let result = Cli::try_parse_from(["gpclient", "--fix-openssl", "diagnostics"]);
    assert_eq!(result.is_ok(), !cfg!(target_os = "macos"));
    for flag in ["-h", "--help"] {
      let help = Cli::try_parse_from(["gpclient", flag]).err().unwrap().to_string();
      assert!(!help.contains("--fix-openssl"));
    }
  }

  #[test]
  fn diagnostics_accepts_output_options_and_runs_alongside_the_client() {
    let cli = Cli::try_parse_from([
      "gpclient",
      #[cfg(all(unix, not(target_os = "macos")))]
      "--fix-openssl",
      "diagnostics",
      "--json",
      "--output",
      "report.json",
    ])
    .unwrap();
    assert!(matches!(cli.command, CliCommand::Diagnostics(_)));
    assert!(cli.can_run_alongside_client());
  }

  #[test]
  fn resolver_helper_runs_alongside_client_and_is_hidden_from_help() {
    let cli = Cli::try_parse_from([
      "gpclient",
      "resolve-gateway",
      "localhost",
      "--port",
      "444",
      "--disable-ipv6",
    ])
    .unwrap();
    assert!(cli.can_run_alongside_client());
    use clap::CommandFactory;
    let help = Cli::command().render_help().to_string();
    assert!(!help.contains("resolve-gateway"));
  }

  #[test]
  fn lock_file_defaults_to_standard_path() {
    let cli = Cli::try_parse_from(["gpclient", "connect", "portal.example.com"]).expect("cli should parse");

    assert_eq!(cli.lock_file, PathBuf::from(GP_CLIENT_LOCK_FILE));
  }

  #[test]
  fn lock_file_can_be_overridden_after_subcommand() {
    let cli = Cli::try_parse_from([
      "gpclient",
      "connect",
      "portal.example.com",
      "--lock-file",
      "/tmp/gpclient-portal.lock",
    ])
    .expect("global lock file option should parse after subcommand");

    assert_eq!(cli.lock_file, PathBuf::from("/tmp/gpclient-portal.lock"));
  }

  #[test]
  fn hip_can_run_alongside_connected_client() {
    let cli = Cli::try_parse_from([
      "gpclient",
      "hip",
      "--client-version",
      "6.2.4-49",
      "--client-os",
      "Mac",
      "--cookie",
      "user=alice",
      "--md5",
      "test",
    ])
    .expect("HIP arguments should parse");

    assert!(cli.can_run_alongside_client());
  }

  #[test]
  #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
  fn launch_gui_accepts_auth_callback() {
    let cli = Cli::try_parse_from([
      "gpclient",
      "launch-gui",
      "globalprotectcallback:cas-as=1&un=alice@example.com&token=token",
    ])
    .expect("authentication callback should parse");

    assert!(matches!(
      &cli.command,
      CliCommand::LaunchGui(args) if args.is_auth_callback()
    ));
    assert!(cli.can_run_alongside_client());
  }

  #[test]
  #[cfg(unix)]
  fn login_launch_has_a_distinct_mode() {
    assert!(Cli::try_parse_from(["gpclient", "launch-gui", "--autostart"]).is_ok());
    assert!(Cli::try_parse_from(["gpclient", "launch-gui", "--autostart", "--minimized"]).is_err());
  }

  #[test]
  #[cfg(target_os = "linux")]
  fn launch_gui_interface_accepts_minimized_launch_but_not_an_auth_callback() {
    for variant in ["tauri", "nsh"] {
      assert!(Cli::try_parse_from(["gpclient", "launch-gui", "--interface", variant, "--minimized"]).is_ok());
      assert!(
        Cli::try_parse_from([
          "gpclient",
          "launch-gui",
          "--interface",
          variant,
          "globalprotectcallback:token"
        ])
        .is_err()
      );
    }
    assert!(Cli::try_parse_from(["gpclient", "launch-gui", "--interface", "unknown"]).is_err());
  }

  #[test]
  #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
  fn launch_gui_rejects_callback_with_minimized() {
    assert!(Cli::try_parse_from(["gpclient", "launch-gui", "globalprotectcallback:token", "--minimized",]).is_err());
  }

  #[test]
  #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
  fn launch_gui_rejects_non_callback_positional() {
    assert!(Cli::try_parse_from(["gpclient", "launch-gui", "https://example.com/callback"]).is_err());
  }

  fn parse_cli(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).expect("arguments should parse")
  }

  /// Text stays the default: a plain `gpclient connect` must keep the output it
  /// has always had, or every existing user's terminal changes under them.
  #[test]
  fn log_format_defaults_to_text() {
    assert_eq!(parse_cli(&["gpclient", "disconnect"]).log_format, LogFormat::Text);
  }

  #[test]
  fn log_format_accepts_json() {
    assert_eq!(
      parse_cli(&["gpclient", "--log-format", "json", "disconnect"]).log_format,
      LogFormat::Json
    );
  }

  /// An unknown value is a mistake worth reporting rather than silently
  /// falling back to text, which would leave a caller parsing prose.
  #[test]
  fn log_format_rejects_an_unknown_value() {
    // `.err()` rather than `unwrap_err()`: the Ok side is `Cli`, which is not
    // `Debug`, and it is not worth deriving it just to print an error we expect.
    let err = Cli::try_parse_from(["gpclient", "--log-format", "yaml", "disconnect"])
      .err()
      .expect("an unknown log format should be rejected");
    let msg = err.to_string();
    assert!(msg.contains("yaml"), "error should name the input: {msg}");
    assert!(msg.contains("json"), "error should list the valid values: {msg}");
  }

  /// A `Write` that keeps what was written, so the logger can be driven for
  /// real instead of asserting on how it was configured.
  #[derive(Clone, Default)]
  struct Captured(Arc<Mutex<Vec<u8>>>);

  impl Captured {
    fn contents(&self) -> String {
      String::from_utf8(self.0.lock().unwrap().clone()).expect("log output should be UTF-8")
    }
  }

  impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
      self.0.lock().unwrap().extend_from_slice(buf);
      Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
      Ok(())
    }
  }

  fn log_one_record(args: &[&str]) -> String {
    let captured = Captured::default();
    let logger = build_logger(&parse_cli(args))
      .target(env_logger::Target::Pipe(Box::new(captured.clone())))
      .build();

    // Drive the logger directly: `init()` installs a global that a second test
    // could not replace.
    logger.log(
      &log::Record::builder()
        .level(log::Level::Info)
        .target("gpclient")
        .args(format_args!("connected to {}", "vpn.example.com"))
        .build(),
    );
    logger.flush();

    captured.contents()
  }

  #[test]
  fn unicode_property_log_filters_keep_matching_and_excluding_records() {
    for (pattern, matching, excluded) in [
      (r"\p{Greek}", "α", "plain ASCII"),
      (r"\p{Mark}", "\u{0301}", "plain ASCII"),
      (r"\p{Alphabetic}", "α", "123"),
      (r"\p{Grapheme_Extend}", "\u{0301}", "plain ASCII"),
    ] {
      let captured = Captured::default();
      let logger = build_logger(&parse_cli(&["gpclient", "disconnect"]))
        .parse_filters(&format!("info/{pattern}"))
        .target(env_logger::Target::Pipe(Box::new(captured.clone())))
        .build();
      for message in [excluded, matching] {
        logger.log(
          &log::Record::builder()
            .level(log::Level::Info)
            .target("gpclient")
            .args(format_args!("{message}"))
            .build(),
        );
      }
      let output = captured.contents();
      assert!(
        output.contains(matching),
        "filter {pattern} dropped its matching record"
      );
      assert!(
        !output.contains(excluded),
        "filter {pattern} allowed an excluded record"
      );
    }
  }

  /// The point of the flag: with `json`, a caller gets fields, and gets them one
  /// record per line so the stream can be read incrementally.
  #[test]
  fn json_format_emits_one_json_object_per_record() {
    let out = log_one_record(&["gpclient", "--log-format", "json", "disconnect"]);

    let lines: Vec<_> = out.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly one line, got: {out:?}");

    let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap_or_else(|e| panic!("not JSON: {out:?} ({e})"));
    assert_eq!(v["level"], "INFO");
    assert_eq!(v["target"], "gpclient");
    assert_eq!(v["message"], "connected to vpn.example.com");
  }

  #[test]
  fn text_format_is_left_alone() {
    let out = log_one_record(&["gpclient", "disconnect"]);

    assert!(out.contains("connected to vpn.example.com"), "message missing: {out:?}");
    assert!(
      serde_json::from_str::<serde_json::Value>(out.trim()).is_err(),
      "text output should not be JSON: {out:?}"
    );
  }
}

#[cfg(all(test, windows))]
mod windows_tests {
  use super::*;

  #[test]
  fn terminal_auth_and_generated_hip_are_available() {
    assert!(Cli::try_parse_from(["gpclient", "connect", "vpn.example.com", "--cookie-only", "--hip"]).is_ok());
  }

  #[test]
  fn unix_only_workflows_are_unavailable() {
    for flag in [
      "--background",
      "--dashboard",
      "--lock-file",
      "--script",
      "--hip-user",
      "--script-tun",
    ] {
      assert!(
        Cli::try_parse_from(["gpclient", "connect", "vpn.example.com", flag]).is_err(),
        "{flag}"
      );
    }
    assert!(Cli::try_parse_from(["gpclient", "disconnect"]).is_err());
  }
}
