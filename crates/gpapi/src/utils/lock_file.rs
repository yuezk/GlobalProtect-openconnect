use std::path::{Path, PathBuf};

use common::paths::service_lock_file;
use thiserror::Error;
use tokio::fs;

#[cfg(unix)]
pub struct LockFile {
  path: PathBuf,
  _file: std::fs::File,
}
pub fn dev_service_lock_file_path(bootstrap_socket: impl AsRef<Path>) -> PathBuf {
  bootstrap_socket.as_ref().with_file_name("gpservice.lock")
}

#[cfg(unix)]
impl LockFile {
  pub fn acquire(path: PathBuf, pid: u32) -> anyhow::Result<Self> {
    use std::{
      io::{Read, Seek, Write},
      os::unix::fs::OpenOptionsExt,
    };
    let mut file = std::fs::OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .custom_flags(nix::libc::O_NOFOLLOW)
      .open(&path)?;
    file
      .try_lock()
      .map_err(|_| anyhow::anyhow!("Service lock unavailable"))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    if !text.is_empty() {
      let old = LockInfo::parse(&text)?;
      let old = nix::unistd::Pid::from_raw(old.pid.try_into()?);
      anyhow::ensure!(
        matches!(nix::sys::signal::kill(old, None), Err(nix::errno::Errno::ESRCH)),
        "Previous service may still be running"
      );
    }
    file.rewind()?;
    file.set_len(0)?;
    write!(file, "{pid}")?;
    Ok(Self { path, _file: file })
  }
}
#[cfg(unix)]
impl Drop for LockFile {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.path);
  }
}
#[derive(Error, Debug)]
pub enum LockFileError {
  #[error("Failed to read lock file: {0}")]
  IoError(#[from] std::io::Error),

  #[error("Invalid lock file format: expected PID")]
  InvalidFormat,

  #[error("Invalid PID value: {0}")]
  InvalidPid(std::num::ParseIntError),

  #[error("Invalid port value: {0}")]
  InvalidPort(std::num::ParseIntError),
}

pub struct LockInfo {
  pub pid: u32,
}

impl LockInfo {
  async fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self, LockFileError> {
    let content = fs::read_to_string(path).await?;
    Self::parse(&content)
  }

  fn parse(content: &str) -> Result<Self, LockFileError> {
    let mut parts = content.trim().split(':');

    let pid = parts
      .next()
      .ok_or(LockFileError::InvalidFormat)?
      .parse()
      .map_err(LockFileError::InvalidPid)?;

    if let Some(port) = parts.next() {
      port.parse::<u16>().map_err(LockFileError::InvalidPort)?;
    }
    if parts.next().is_some() || pid == 0 || pid > i32::MAX as u32 {
      return Err(LockFileError::InvalidFormat);
    }
    Ok(Self { pid })
  }
}

pub async fn gpservice_lock_info() -> Result<LockInfo, LockFileError> {
  gpservice_lock_info_at(service_lock_file()).await
}

pub async fn gpservice_lock_info_at(path: impl AsRef<Path>) -> Result<LockInfo, LockFileError> {
  LockInfo::from_file(path).await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_parse_valid_input() {
    let info = LockInfo::parse("1234:8080").unwrap();
    assert_eq!(info.pid, 1234);
    assert_eq!(LockInfo::parse("1234").unwrap().pid, 1234);
  }

  #[test]
  fn test_parse_invalid_format() {
    assert!(matches!(
      LockInfo::parse("123:456:789"),
      Err(LockFileError::InvalidFormat)
    ));
  }

  #[test]
  fn test_parse_invalid_numbers() {
    assert!(matches!(LockInfo::parse("abc:8080"), Err(LockFileError::InvalidPid(_))));

    assert!(matches!(
      LockInfo::parse("1234:abc"),
      Err(LockFileError::InvalidPort(_))
    ));
  }

  #[test]
  fn dev_service_lock_file_is_next_to_the_bootstrap_socket() {
    assert_eq!(
      dev_service_lock_file_path("/var/run/gpservice-dev-123/dev-bootstrap.sock"),
      PathBuf::from("/var/run/gpservice-dev-123/gpservice.lock")
    );
  }

  #[cfg(unix)]
  #[test]
  fn exclusive_and_legacy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("service.lock");
    let pid = std::process::id();
    let lock = LockFile::acquire(path.clone(), pid).unwrap();
    assert!(LockFile::acquire(path.clone(), pid).is_err());
    drop(lock);
    let legacy = format!("{pid}:1234");
    std::fs::write(&path, &legacy).unwrap();
    assert!(LockFile::acquire(path.clone(), pid).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), legacy);
  }
}
