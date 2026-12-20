use serde::{Deserialize, Serialize};

use crate::service::{vpn_env::VpnEnv, vpn_state::VpnState};

/// Events that can be emitted by the service
#[derive(Debug, Serialize, Deserialize, Clone)]
pub enum ProtocolEvent {
  TunnelState(Option<crate::session::desktop::tunnel::TunnelState>),
  VpnEnv(VpnEnv),
  VpnState(VpnState),
  ActiveGui,
  ResumeConnection,
}
