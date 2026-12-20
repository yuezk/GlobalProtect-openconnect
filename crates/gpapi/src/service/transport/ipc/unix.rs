//! One attachment per request on an admitted Unix control socket.
use super::{Channel, SessionInfo};
use anyhow::{Context, ensure};
use rustix::net::{
  RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer, SendAncillaryMessage,
  SendFlags, recvmsg, sendmsg,
};
use std::{
  io::{self, IoSlice, IoSliceMut},
  mem::MaybeUninit,
  os::fd::AsFd,
};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt, Interest},
  net::UnixStream,
};

const ATTACH: u8 = 1;
const MAX_INFO: usize = 1024;
pub fn bootstrap(
  mut socket: std::os::unix::net::UnixStream,
) -> anyhow::Result<(std::os::unix::net::UnixStream, SessionInfo)> {
  use std::io::Read;
  socket.set_nonblocking(false)?;
  socket.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
  let mut header = [0; 4];
  socket.read_exact(&mut header)?;
  let size = u32::from_be_bytes(header) as usize;
  ensure!((1..=MAX_INFO).contains(&size), "Invalid session metadata length");
  let mut bytes = vec![0; size];
  socket.read_exact(&mut bytes)?;
  socket.set_read_timeout(None)?;
  socket.set_nonblocking(true)?;
  Ok((socket, parse_info(&bytes)?))
}

pub async fn publish(control: &mut UnixStream, info: &SessionInfo) -> anyhow::Result<()> {
  let bytes = serde_json::to_vec(info)?;
  ensure!(bytes.len() <= MAX_INFO, "Oversized session metadata");
  control.write_u32(bytes.len() as u32).await?;
  control.write_all(&bytes).await?;
  Ok(())
}

pub async fn read_info(control: &mut UnixStream) -> anyhow::Result<SessionInfo> {
  let size = control.read_u32().await? as usize;
  ensure!((1..=MAX_INFO).contains(&size), "Invalid session metadata length");
  let mut bytes = vec![0; size];
  control.read_exact(&mut bytes).await?;
  parse_info(&bytes)
}
fn parse_info(bytes: &[u8]) -> anyhow::Result<SessionInfo> {
  let info: SessionInfo = serde_json::from_slice(bytes)?;
  #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
  ensure!(
    info.device_anchor.as_ref().is_some_and(|a| a.validate()),
    "Invalid Device Anchor"
  );
  Ok(info)
}

pub async fn accept(control: &mut UnixStream) -> anyhow::Result<Option<Channel<UnixStream>>> {
  Ok(next_stream(control).await?.map(Channel::new))
}
pub async fn next_stream(control: &mut UnixStream) -> anyhow::Result<Option<UnixStream>> {
  let mut byte = [0];
  if control.read(&mut byte).await? == 0 {
    return Ok(None);
  }
  ensure!(byte == [ATTACH], "Invalid attachment request");
  Ok(Some(grant(control).await?))
}
pub async fn grant(control: &UnixStream) -> anyhow::Result<UnixStream> {
  let (client, server) = UnixStream::pair()?;
  control
    .async_io(Interest::WRITABLE, || {
      let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
      let fds = [client.as_fd()];
      let mut ancillary = SendAncillaryBuffer::new(&mut buf);
      if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("Cannot encode attachment descriptor"));
      }
      let size = sendmsg(
        control.as_fd(),
        &[IoSlice::new(&[ATTACH])],
        &mut ancillary,
        SendFlags::empty(),
      )?;
      if size != 1 {
        return Err(io::Error::other("Incomplete descriptor handoff"));
      }
      Ok(())
    })
    .await?;
  Ok(server)
}

pub async fn connect(control: &mut UnixStream) -> anyhow::Result<Channel<UnixStream>> {
  Ok(Channel::new(request(control).await?))
}
pub async fn request(control: &mut UnixStream) -> anyhow::Result<UnixStream> {
  control.write_u8(ATTACH).await?;
  receive(control).await
}
pub async fn receive(control: &UnixStream) -> anyhow::Result<UnixStream> {
  let fd = control
    .async_io(Interest::READABLE, || {
      let mut buf = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
      let mut ancillary = RecvAncillaryBuffer::new(&mut buf);
      let mut byte = [0];
      #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
      let flags = RecvFlags::CMSG_CLOEXEC;
      #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
      let flags = RecvFlags::empty();
      let msg = recvmsg(
        control.as_fd(),
        &mut [IoSliceMut::new(&mut byte)],
        &mut ancillary,
        flags,
      )?;
      let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid attachment descriptor");
      if msg.bytes != 1 || byte != [ATTACH] || msg.flags.contains(ReturnFlags::CTRUNC) {
        return Err(invalid());
      }
      let mut messages = ancillary.drain();
      let Some(RecvAncillaryMessage::ScmRights(mut fds)) = messages.next() else {
        return Err(invalid());
      };
      let fd = fds.next().ok_or_else(invalid)?;
      if fds.next().is_some() || messages.next().is_some() {
        return Err(invalid());
      }
      #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
      rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
      Ok(fd)
    })
    .await
    .context("Service did not supply an attachment")?;
  let socket = socket2::Socket::from(fd);
  ensure!(
    socket.r#type()? == socket2::Type::STREAM && socket.peer_addr()?.is_unix(),
    "Expected a connected Unix stream"
  );
  socket.set_nonblocking(true)?;
  Ok(UnixStream::from_std(socket.into())?)
}
