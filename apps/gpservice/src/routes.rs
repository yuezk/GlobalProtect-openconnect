use std::sync::Arc;

use axum::{
  Router,
  extract::DefaultBodyLimit,
  routing::{get, post},
};

use crate::{handlers, ws_server::WsServerContext};

pub(crate) fn routes(ctx: Arc<WsServerContext>) -> Router {
  Router::new()
    .route("/health", get(handlers::health))
    .route(
      "/active-gui",
      post(handlers::active_gui).layer(DefaultBodyLimit::max(4096)),
    )
    .route("/ws", get(handlers::ws_handler))
    .with_state(ctx)
}
