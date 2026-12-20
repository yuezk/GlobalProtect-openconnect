use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
  #[error("message exceeds transport limit")]
  MessageTooLarge,

  #[error("transport serialization failed")]
  Serialization(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum HandshakeRejection {
  VersionMismatch { client: String, service: String },
  HipProtocolMismatch { client: u16, service: u16 },
  ReconnectSuperseded,
  Unauthorized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceErrorCode {
  InvalidRequest,
  Busy,
  ChecksumFailed,
  InstallFailed,
  Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CloseReason {
  VersionMismatch,
  Unauthorized,
  SessionReplaced,
  HandshakeFailed,
  MalformedMessage,
  MessageTooLarge,
  HandshakeTimeout,
  ReconnectSuperseded,
  InternalError,
  ServiceRestarted,
  HeartbeatTimeout,
}
