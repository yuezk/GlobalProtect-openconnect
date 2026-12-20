//! Native desktop message framing. Only use with an already admitted stream.
use super::{
  ClientMessage, CloseReason, HIP_PROTOCOL_VERSION, HandshakeRejection, MAX_PLAINTEXT, MAX_PRODUCT_VERSION,
  ServerPrelude,
};
use crate::device_anchor::DeviceAnchor;
use anyhow::{Context, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LengthDelimitedCodec};
use uuid::Uuid;

#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;
#[cfg(unix)]
use unix::connect;
#[cfg(windows)]
use windows::connect;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInfo {
  pub service_instance_id: Uuid,
  pub session_id: Uuid,
  pub product_version: String,
  pub device_anchor: Option<DeviceAnchor>,
}

impl SessionInfo {
  pub fn session_id(&self) -> Uuid {
    self.session_id
  }
  pub fn service_instance_id(&self) -> Uuid {
    self.service_instance_id
  }
  pub fn product_version(&self) -> &str {
    &self.product_version
  }
  pub fn device_anchor(&self) -> Option<&DeviceAnchor> {
    self.device_anchor.as_ref()
  }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
  pub product_version: String,
  pub hip_protocol_version: u16,
}

impl Hello {
  pub fn check(self, service: &str) -> Result<(), HandshakeRejection> {
    if self.product_version != service
      || self.product_version.is_empty()
      || self.product_version.len() > MAX_PRODUCT_VERSION
    {
      return Err(HandshakeRejection::VersionMismatch {
        client: self.product_version,
        service: service.into(),
      });
    }
    if self.hip_protocol_version != HIP_PROTOCOL_VERSION {
      return Err(HandshakeRejection::HipProtocolMismatch {
        client: self.hip_protocol_version,
        service: HIP_PROTOCOL_VERSION,
      });
    }
    Ok(())
  }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "control", rename_all = "camelCase", deny_unknown_fields)]
pub enum Control {
  Ping,
  Pong,
  Close { reason: CloseReason },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Incoming<T> {
  Control(Control),
  Message(T),
}

/// Retain partial reads across select! cancellation. A failed write ends the attachment.
pub struct Channel<S>(Framed<S, LengthDelimitedCodec>);

impl<S: AsyncRead + AsyncWrite + Unpin> Channel<S> {
  pub fn new(stream: S) -> Self {
    Self(
      LengthDelimitedCodec::builder()
        .max_frame_length(MAX_PLAINTEXT)
        .new_framed(stream),
    )
  }

  pub async fn send(&mut self, message: &impl Serialize) -> anyhow::Result<()> {
    let data = super::message::encode(message)?;

    tokio::time::timeout(Duration::from_secs(5), self.0.send(data.as_slice()))
      .await
      .context("IPC write timed out")??;
    Ok(())
  }

  pub async fn receive<T: DeserializeOwned>(&mut self) -> anyhow::Result<T> {
    let data = self.0.next().await.context("IPC stream closed")??;
    ensure!(!data.is_empty(), "Empty IPC frame");
    Ok(super::message::decode(&data)?)
  }

  pub async fn attach(&mut self, version: &str) -> anyhow::Result<Result<(), HandshakeRejection>> {
    self
      .send(&Hello {
        product_version: version.into(),
        hip_protocol_version: HIP_PROTOCOL_VERSION,
      })
      .await?;
    match self.receive::<ServerPrelude>().await? {
      ServerPrelude::Rejected(reason) => Ok(Err(reason)),
      ServerPrelude::Ready => {
        self
          .send(&ClientMessage::Attach {
            last_event_revision: None,
          })
          .await?;
        Ok(Ok(()))
      }
    }
  }
}

#[cfg(unix)]
pub type ClientStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type ClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

#[derive(Debug)]
pub struct Lease {
  pub info: SessionInfo,
  requests: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<Channel<ClientStream>>>,
}
impl std::ops::Deref for Lease {
  type Target = SessionInfo;
  fn deref(&self) -> &SessionInfo {
    &self.info
  }
}
impl Lease {
  pub fn start(
    info: SessionInfo,
    mut stream: ClientStream,
  ) -> (Self, impl std::future::Future<Output = anyhow::Result<()>>) {
    use tokio::io::AsyncReadExt;
    let (requests, mut rx) = tokio::sync::mpsc::channel(1);
    (Self { info, requests }, async move {
      let mut byte = [0];
      loop {
        tokio::select! {
          read = stream.read(&mut byte) => {
            ensure!(read? == 0, "Unexpected service lease data");
            return Ok(());
          }
          request = rx.recv() => {
            let Some(reply) = request else { return Ok(()) };
            let channel = tokio::time::timeout(Duration::from_secs(5), connect(&mut stream)).await??;
            let _ = reply.send(channel);
          }
        }
      }
    })
  }
  pub async fn open(&self) -> anyhow::Result<Channel<ClientStream>> {
    let (reply, stream) = tokio::sync::oneshot::channel();
    self.requests.send(reply).await.context("Desktop lease ended")?;
    stream.await.context("Service did not supply a stream")
  }
}
#[cfg(test)]
mod tests {
  use super::*;
  use tokio::io::{AsyncWriteExt, duplex};

  #[tokio::test]
  async fn partial_frames_survive_interrupted_reads() {
    let (mut writer, reader) = duplex(128);
    let mut channel = Channel::new(reader);
    let ping = serde_json::to_vec(&Control::Ping).unwrap();
    writer.write_u32(ping.len() as u32).await.unwrap();
    writer.write_all(&ping[..3]).await.unwrap();
    tokio::select! {
      biased;
      _ = channel.receive::<Control>() => panic!("partial body was accepted"),
      _ = std::future::ready(()) => {}
    }
    writer.write_all(&ping[3..]).await.unwrap();
    assert!(matches!(
      channel.receive::<Incoming<ClientMessage>>().await.unwrap(),
      Incoming::Control(Control::Ping)
    ));
  }

  #[tokio::test]
  async fn rejects_invalid_lengths_and_truncated_frames() {
    for length in [0, MAX_PLAINTEXT + 1] {
      let (mut writer, reader) = duplex(16);
      writer.write_u32(length as u32).await.unwrap();
      let mut channel = Channel::new(reader);
      let result = tokio::time::timeout(Duration::from_secs(1), channel.receive::<Control>())
        .await
        .unwrap();
      assert!(result.is_err());
    }
    let (mut writer, reader) = duplex(16);
    writer.write_u32(9).await.unwrap();
    writer.write_all(b"{}").await.unwrap();
    drop(writer);
    assert!(Channel::new(reader).receive::<serde_json::Value>().await.is_err());
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn closing_an_attachment_leaves_the_control_socket_open() {
    let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
    let (outgoing, incoming) = tokio::join!(unix::connect(&mut client), unix::accept(&mut server));
    let mut client_stream = outgoing.unwrap();
    let mut server_stream = incoming.unwrap().unwrap();
    server_stream.send(&Control::Ping).await.unwrap();
    assert!(matches!(
      client_stream.receive::<Control>().await.unwrap(),
      Control::Ping
    ));
    client_stream.send(&Control::Pong).await.unwrap();
    assert!(matches!(
      server_stream.receive::<Control>().await.unwrap(),
      Control::Pong
    ));
    drop(client_stream);
    assert!(server_stream.receive::<Control>().await.is_err());
    drop(client);
    assert!(unix::accept(&mut server).await.unwrap().is_none());
  }

  #[cfg(unix)]
  #[tokio::test]
  async fn missing_descriptor_fails_closed() {
    let (mut client, mut server) = tokio::net::UnixStream::pair().unwrap();
    server.write_u8(1).await.unwrap();
    assert!(unix::connect(&mut client).await.is_err());
  }
}
