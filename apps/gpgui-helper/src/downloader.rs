use std::io::Write;

use anyhow::bail;
use futures_util::StreamExt;
use log::info;
use reqwest::Client;
use tempfile::NamedTempFile;
use tokio::sync::watch;

pub async fn download_file(
  client: &Client,
  url: &str,
  progress: watch::Sender<Option<f64>>,
) -> anyhow::Result<NamedTempFile> {
  let res = client.get(url).send().await?.error_for_status()?;
  let content_length = res.content_length().unwrap_or(0);

  info!("Content length: {}", content_length);

  let mut current_length = 0;
  let mut stream = res.bytes_stream();

  let mut file = NamedTempFile::new()?;

  while let Some(item) = stream.next().await {
    let chunk = item?;
    let chunk_size = chunk.len() as u64;

    file.write_all(&chunk)?;

    current_length += chunk_size;
    if content_length > 0 {
      progress.send_replace(Some(current_length as f64 / content_length as f64 * 100.0));
    }
  }

  if content_length > 0 && current_length != content_length {
    bail!("Download incomplete");
  }

  info!("Downloaded to: {:?}", file.path());

  Ok(file)
}

pub async fn fetch_checksum(client: &Client, url: &str) -> anyhow::Result<String> {
  let res = client.get(url).send().await?.error_for_status()?;
  Ok(res.text().await?.trim().to_string())
}
