mod error;
mod handshake;
pub mod ipc;
mod message;

pub use error::{CloseReason, HandshakeRejection, ServiceErrorCode, TransportError};
pub use handshake::ServerPrelude;
pub use message::{ClientMessage, ServerMessage, ServiceRejection, ServiceResult};

/// First request read before a Windows service captures its pipe client's token.
pub const WINDOWS_ADMISSION_REQUEST: [u8; 4] = *b"GPC1";
pub const MAX_PRODUCT_VERSION: usize = 64;
pub const HIP_PROTOCOL_VERSION: u16 = 1;
pub const MAX_PLAINTEXT: usize = 60 * 1024;
pub const MAX_SERVICE_MESSAGE: usize = 256;

/// Private desktop control messages; never carry credentials.
pub const DESKTOP_GUI_EXITED: u8 = 0;
pub const DESKTOP_RENDERING_RETRY: u8 = 1;
pub const DESKTOP_SWITCH_BEGIN: u8 = 2;
pub const DESKTOP_SWITCH_COMMIT: u8 = 3;
pub const DESKTOP_SWITCH_CANCEL: u8 = 4;
/// Query whether the service package can install GUI runtime dependencies; replies with 0 or 1.
pub const DESKTOP_GUI_INSTALLER: u8 = 5;
