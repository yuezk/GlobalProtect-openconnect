//! Hand off a private desktop channel through exec without leaking it to later children.
use std::{
  io,
  os::{fd::AsFd, unix::net::UnixStream},
};

use anyhow::ensure;
use socket2::{Socket, Type};

/// Only the privileged service creates child channels and supplies their attachment descriptors.
pub fn take_service_stdin() -> anyhow::Result<UnixStream> {
  let socket = take_stdin()?;
  #[cfg(target_os = "linux")]
  let uid = nix::sys::socket::getsockopt(&socket, nix::sys::socket::sockopt::PeerCredentials)?.uid();
  #[cfg(not(target_os = "linux"))]
  let uid = nix::unistd::getpeereid(&socket)?.0.as_raw();
  ensure!(uid == 0, "Expected a privileged desktop service");
  Ok(socket)
}

/// Call during single-threaded startup, before reading stdin or launching workers.
pub fn take_stdin() -> anyhow::Result<UnixStream> {
  let channel = Socket::from(io::stdin().as_fd().try_clone_to_owned()?);
  ensure!(
    channel.r#type()? == Type::STREAM && channel.peer_addr()?.is_unix(),
    "Expected a connected Unix stream on stdin"
  );
  let null = std::fs::File::open("/dev/null")?;
  nix::unistd::dup2_stdin(&null)?;
  Ok(channel.into())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    io::{Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    process::{Command, Stdio},
  };

  #[test]
  fn rejects_ordinary_stdin() {
    let status = Command::new(std::env::current_exe().unwrap())
      .args(["--ignored", "--exact", "process::desktop_ipc::tests::invalid_receiver"])
      .stdin(Stdio::piped())
      .output()
      .unwrap();
    assert!(status.status.success(), "{status:?}");
  }

  #[test]
  #[ignore = "subprocess for rejects_ordinary_stdin"]
  fn invalid_receiver() {
    assert!(take_stdin().is_err());
  }

  #[test]
  fn inherited_socket_is_private_and_bidirectional() {
    let (mut parent, child) = UnixStream::pair().unwrap();
    parent.write_all(b"ping").unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
      .args(["--ignored", "--exact", "process::desktop_ipc::tests::receiver"])
      .stdin(Stdio::from(OwnedFd::from(child)))
      .output()
      .unwrap();
    assert!(result.status.success(), "{result:?}");
    let mut reply = Vec::new();
    parent.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"pong");
  }

  #[test]
  #[ignore = "subprocess for inherited_socket_is_private_and_bidirectional"]
  fn receiver() {
    let mut channel = take_stdin().unwrap();
    let mut request = [0; 4];
    channel.read_exact(&mut request).unwrap();
    assert_eq!(&request, b"ping");
    let status = Command::new("sh")
      .args(["-c", "test /dev/stdin -ef /dev/null && test ! -S /dev/fd/$1", "probe"])
      .arg(channel.as_raw_fd().to_string())
      .status()
      .unwrap();
    assert!(status.success());
    channel.write_all(b"pong").unwrap();
  }
}
