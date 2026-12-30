use std::{
  fs::{self, File, OpenOptions, Permissions},
  io::{self, BufRead, BufReader, Read, Write},
  net::Shutdown,
  os::unix::{
    fs::{OpenOptionsExt, PermissionsExt},
    net::UnixStream,
  },
  path::{Path, PathBuf},
};

use anyhow::Context;

const FILE_BYTES: usize = 10 * 1024 * 1024;
const ARCHIVES: usize = 3;

/// The service, GUI and helper share the sending end. Only the launcher opens log files.
pub(super) struct DesktopLog {
  pub stream: UnixStream,
  writer: tokio::task::JoinHandle<io::Result<()>>,
}

impl DesktopLog {
  pub fn start(path: &str) -> io::Result<Self> {
    let path = PathBuf::from(path);
    let file = open_log(&path)?;
    let (reader, stream) = UnixStream::pair()?;
    let writer = tokio::task::spawn_blocking(move || {
      let mut reader = BufReader::new(reader);
      if let Err(error) = write_log(&mut reader, &path, file) {
        // Keep stderr writable even when the filesystem is full. A broken
        // stderr sink would cause the GUI supervisor to terminate its child.
        log::error!("Desktop logging stopped for this session: {error}");
        io::copy(&mut reader, &mut io::sink())?;
        return Err(error);
      }
      Ok(())
    });
    Ok(Self { stream, writer })
  }

  pub async fn finish(mut self) -> anyhow::Result<()> {
    // Shutdown applies to all duplicates, including stderr inherited by
    // background scripts. The reader still receives all queued bytes.
    self.stream.shutdown(Shutdown::Write)?;
    (&mut self.writer).await?.context("Failed to write desktop log")?;
    Ok(())
  }
}

impl Drop for DesktopLog {
  fn drop(&mut self) {
    // Early launch errors can skip finish().
    let _ = self.stream.shutdown(Shutdown::Write);
  }
}

fn open_log(path: &Path) -> io::Result<File> {
  let file = OpenOptions::new()
    .write(true)
    .create(true)
    .truncate(true)
    .custom_flags(nix::libc::O_NOFOLLOW)
    .mode(0o600)
    .open(path)?;
  // Creation mode alone doesn't restrict an existing log from older releases.
  file.set_permissions(Permissions::from_mode(0o600))?;
  Ok(file)
}

fn rotate(path: &Path) -> io::Result<File> {
  let archive = |index: usize| path.with_added_extension(index.to_string());
  for index in (1..ARCHIVES).rev() {
    let source = archive(index);
    match fs::symlink_metadata(&source) {
      Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
      Err(error) => return Err(error),
      Ok(metadata) if !metadata.is_file() => return Err(io::Error::other("Invalid desktop log archive")),
      Ok(_) => fs::rename(source, archive(index + 1))?,
    }
  }
  fs::rename(path, archive(1))?;
  open_log(path)
}

fn write_log(reader: &mut impl BufRead, path: &Path, mut file: File) -> io::Result<()> {
  let mut remaining = FILE_BYTES;
  let mut line = Vec::new();
  loop {
    // Preserve normal UTF-8 records and bound even newline-free native stderr.
    line.clear();
    let size = reader.by_ref().take(FILE_BYTES as u64).read_until(b'\n', &mut line)?;
    if size == 0 {
      return Ok(());
    }
    if size > remaining {
      file = rotate(path)?;
      remaining = FILE_BYTES;
    }
    file.write_all(&line)?;
    remaining -= size;
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::os::fd::OwnedFd;

  #[tokio::test]
  async fn shutdown_drains_queued_bytes_without_waiting_for_inherited_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpclient.log");
    let log = DesktopLog::start(path.to_str().unwrap()).unwrap();
    let mut inherited = log.stream.try_clone().unwrap();
    inherited.write_all(b"last message").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), log.finish())
      .await
      .expect("inherited stderr blocked shutdown")
      .unwrap();
    assert_eq!(fs::read(path).unwrap(), b"last message");
  }

  #[tokio::test]
  async fn rotation_failure_reports_the_error_and_keeps_stderr_writable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpclient.log");
    fs::create_dir(path.with_added_extension("1")).unwrap();
    let mut log = DesktopLog::start(path.to_str().unwrap()).unwrap();
    log.stream.write_all(&vec![b'x'; FILE_BYTES]).unwrap();
    log.stream.write_all(b"trigger rotation\n").unwrap();
    // Exceed the socket buffer so the reader must keep draining after failure.
    log.stream.write_all(&vec![b'y'; FILE_BYTES]).unwrap();
    assert!(log.finish().await.is_err());
    assert_eq!(fs::metadata(path).unwrap().len(), FILE_BYTES as u64);
  }

  #[test]
  fn tolerates_an_archive_removed_during_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpclient.log");
    let mut file = open_log(&path).unwrap();
    writeln!(file, "first").unwrap();
    file = rotate(&path).unwrap();
    fs::remove_file(path.with_added_extension("1")).unwrap();
    writeln!(file, "second").unwrap();
    rotate(&path).unwrap();
    assert_eq!(fs::read_to_string(path.with_added_extension("1")).unwrap(), "second\n");
  }

  #[tokio::test]
  async fn keeps_a_utf8_record_together_at_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpclient.log");
    fs::write(&path, "old log").unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    let mut log = DesktopLog::start(path.to_str().unwrap()).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    log.stream.write_all(&vec![b'x'; FILE_BYTES - 3]).unwrap();
    log.stream.write_all("\n[東京] connected\n".as_bytes()).unwrap();
    log.finish().await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[東京] connected\n");
    for file in [&path, &path.with_added_extension("1")] {
      assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(
      fs::metadata(dir.path().join("gpclient.log.1")).unwrap().len(),
      FILE_BYTES as u64 - 2
    );
  }

  #[tokio::test]
  async fn rotates_both_live_streams_and_keeps_only_three_archives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gpclient.log");
    let log = DesktopLog::start(path.to_str().unwrap()).unwrap();
    let mut service = log.stream.try_clone().unwrap();
    let mut gui = log.stream.try_clone().unwrap();
    for marker in b'0'..=b'4' {
      service.write_all(&vec![marker; FILE_BYTES - 1]).unwrap();
      gui.write_all(b"\n").unwrap();
    }
    let status = std::process::Command::new("/bin/sh")
      .args(["-c", "echo service >&2"])
      .stderr(OwnedFd::from(service))
      .status()
      .unwrap();
    assert!(status.success());
    writeln!(gui, "gui").unwrap();
    drop(gui);
    log.finish().await.unwrap();

    assert_eq!(fs::read_to_string(&path).unwrap(), "service\ngui\n");
    assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    for (suffix, marker) in [(1, b'4'), (2, b'3'), (3, b'2')] {
      let archive = fs::read(dir.path().join(format!("gpclient.log.{suffix}"))).unwrap();
      assert_eq!(archive.len(), FILE_BYTES);
      assert!(archive[..FILE_BYTES - 1].iter().all(|&byte| byte == marker));
      assert_eq!(archive.last(), Some(&b'\n'));
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
  }
}
