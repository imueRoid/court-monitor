use crate::config::build_version;
use anyhow::{ensure, Result};
use serde::Deserialize;
use std::time::Duration;

const MANIFEST: &str =
    "https://github.com/imueRoid/court-monitor/releases/latest/download/court-monitor-windows-update.json";

#[derive(Deserialize)]
struct Release {
    version: String,
    installer: String,
}

pub async fn latest(installed: &str) -> Result<Option<String>> {
    let Some(current) = build_version(installed) else {
        return Ok(None);
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let mut response = client.get(MANIFEST).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len().saturating_add(chunk.len()) <= 4096,
            "invalid update manifest"
        );
        body.extend_from_slice(&chunk);
    }
    let release: Release = serde_json::from_slice(&body)?;
    Ok((release.installer == "CourtMonitorPC-Setup.exe"
        && build_version(&release.version).is_some_and(|latest| latest > current))
    .then_some(release.version))
}
