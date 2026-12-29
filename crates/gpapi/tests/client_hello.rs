use std::time::Duration;

use rustls::{NamedGroup, server::Acceptor};
use tokio::{io::AsyncReadExt, net::TcpListener};

#[tokio::test]
async fn portal_offers_only_classical_key_exchange() {
  let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let url = format!("https://{}", listener.local_addr().unwrap());
  let client = gpapi::utils::request::client_builder().no_proxy().build().unwrap();
  let request = tokio::spawn(async move { client.get(url).send().await });
  let hello = tokio::time::timeout(Duration::from_secs(5), async {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut acceptor = Acceptor::default();
    let mut buf = [0; 4096];
    loop {
      let n = socket.read(&mut buf).await.unwrap();
      assert_ne!(n, 0);
      let mut input = &buf[..n];
      while !input.is_empty() {
        acceptor.read_tls(&mut input).unwrap();
        if let Some(hello) = acceptor.accept().unwrap() {
          return hello;
        }
      }
    }
  })
  .await
  .unwrap();
  request.abort();
  assert_eq!(
    hello.client_hello().named_groups().unwrap(),
    &[NamedGroup::secp384r1, NamedGroup::X25519, NamedGroup::secp256r1]
  );
}
