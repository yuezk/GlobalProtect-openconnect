use super::{Channel, ClientStream, Lease, SessionInfo};
use crate::service::transport::WINDOWS_ADMISSION_REQUEST;
use anyhow::ensure;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub async fn admit() -> anyhow::Result<(Lease, impl std::future::Future<Output = anyhow::Result<()>>)> {
  let mut stream = crate::windows::connect_service_admission()?;
  stream.write_all(&WINDOWS_ADMISSION_REQUEST).await?;
  let size = stream.read_u32().await? as usize;
  ensure!((1..=1024).contains(&size), "Invalid session metadata");
  let mut bytes = vec![0; size];
  stream.read_exact(&mut bytes).await?;
  let info: SessionInfo = serde_json::from_slice(&bytes)?;
  Ok(Lease::start(info, stream))
}
pub fn pipe_name(id: uuid::Uuid) -> String {
  format!(r"\\.\pipe\GPConnect-Desktop-{id}")
}
pub(super) async fn connect(stream: &mut ClientStream) -> anyhow::Result<Channel<ClientStream>> {
  stream.write_u8(1).await?;
  let mut id = [0; 16];
  stream.read_exact(&mut id).await?;
  let mut pipe = crate::windows::connect_desktop_pipe(&pipe_name(uuid::Uuid::from_bytes(id)))?;
  pipe.write_all(&WINDOWS_ADMISSION_REQUEST).await?;
  Ok(Channel::new(pipe))
}
