use crate::config::build_version;
use anyhow::{ensure, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env, fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use zip::ZipArchive;

const REPO: &str = "https://github.com/imueRoid/court-monitor/releases";
pub const PACKAGE: &str = "court-monitor-app-windows-amd64.zip";
const EXE: &str = "runtime/court-monitor-windows.exe";
const ARCHIVE_LIMIT: usize = 32 * 1024 * 1024;
const EXTRACT_LIMIT: u64 = 96 * 1024 * 1024;
pub const RESTART: i32 = 75;

#[derive(Clone, Deserialize)]
pub struct Release {
    pub version: String,
    installer: String,
    package: Option<String>,
    runtime: Option<String>,
    sha256: Option<String>,
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub struct Updates {
    root: PathBuf,
    pub runtime: String,
    client: Client,
}

impl Updates {
    pub fn new(folder: &Path) -> Result<Self> {
        Ok(Self {
            root: folder.join("app-updates"),
            runtime: env::var("COURT_WINDOWS_RUNTIME").unwrap_or_default(),
            client: Client::builder()
                .timeout(Duration::from_secs(45))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 || attempt.url().scheme() != "https" {
                        attempt.error("unexpected Windows release redirect")
                    } else {
                        attempt.follow()
                    }
                }))
                .build()?,
        })
    }

    pub fn enabled(&self, installed: &str) -> bool {
        env::var("COURT_AUTO_UPDATE").as_deref() != Ok("false")
            && build_version(installed).is_some()
    }

    pub fn compatible(&self, release: &Release) -> bool {
        is_digest(&self.runtime)
            && release.runtime.as_deref() == Some(self.runtime.as_str())
            && release.package.as_deref() == Some(PACKAGE)
            && release.sha256.as_deref().is_some_and(is_digest)
    }

    pub fn marker(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    pub async fn latest(&self, installed: &str) -> Result<Option<Release>> {
        let url = format!("{REPO}/latest/download/court-monitor-windows-update.json");
        let body = self.download(&url, 4096).await?;
        let release: Release = serde_json::from_slice(&body)?;
        Ok((release.installer == "CourtMonitorPC-Setup.exe"
            && build_version(&release.version)
                .is_some_and(|latest| Some(latest) > build_version(installed)))
        .then_some(release))
    }

    async fn download(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        let mut response = self.client.get(url).send().await?.error_for_status()?;
        ensure!(
            response.url().scheme() == "https",
            "unexpected update download protocol"
        );
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len().saturating_add(chunk.len()) <= limit,
                "update download is too large"
            );
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    pub async fn stage(&self, release: &Release) -> Result<()> {
        ensure!(self.compatible(release), "Windows runtime changed");
        let version = release.version.clone();
        let runtime = self.runtime.clone();
        let root = self.root.clone();
        let digest = release
            .sha256
            .clone()
            .context("missing Windows package hash")?;
        let data = self
            .download(
                &format!("{REPO}/download/app-v{version}/{PACKAGE}"),
                ARCHIVE_LIMIT,
            )
            .await?;
        ensure!(
            hex::encode(Sha256::digest(&data)) == digest,
            "Windows package hash mismatch"
        );
        tokio::task::spawn_blocking(move || stage_package(&root, &version, &runtime, &data)).await?
    }
}

fn stage_package(root: &Path, version: &str, runtime: &str, bytes: &[u8]) -> Result<()> {
    ensure!(
        build_version(version).is_some() && is_digest(runtime),
        "invalid release"
    );
    let versions = root.join("versions");
    fs::create_dir_all(&versions)?;
    let temporary = tempfile::tempdir_in(&versions)?;
    extract_package(bytes, temporary.path())?;
    fs::write(temporary.path().join("runtime-id"), runtime)?;
    let destination = versions.join(version);
    if destination.exists() {
        fs::remove_dir_all(&destination)?;
    }
    fs::rename(temporary.path(), &destination)?;
    let mut marker = tempfile::NamedTempFile::new_in(root)?;
    writeln!(marker, "{version}")?;
    marker.as_file().sync_all()?;
    marker.persist(root.join("pending"))?;
    Ok(())
}

fn extract_package(bytes: &[u8], folder: &Path) -> Result<()> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    ensure!(archive.len() <= 400, "too many Windows update files");
    let mut total = 0u64;
    let mut seen = HashSet::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().to_owned();
        let static_name = name.strip_prefix("server/static/").is_some_and(|name| {
            name.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
            }) && [".html", ".css", ".js"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        });
        ensure!(
            entry.is_file()
                && !entry.is_symlink()
                && (name == EXE || static_name)
                && seen.insert(name.clone()),
            "unexpected Windows update file"
        );
        total = total
            .checked_add(entry.size())
            .context("invalid Windows package size")?;
        ensure!(total <= EXTRACT_LIMIT, "Windows package is too large");
        let path = folder.join(name);
        fs::create_dir_all(path.parent().context("missing update folder")?)?;
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        let declared = entry.size();
        let copied = std::io::copy(
            &mut std::io::Read::take(&mut entry, declared + 1),
            &mut output,
        )?;
        ensure!(copied == declared, "Windows package size mismatch");
    }
    for required in [
        EXE,
        "server/static/index.html",
        "server/static/app.js",
        "server/static/login.html",
    ] {
        ensure!(
            seen.contains(required),
            "Windows update package is incomplete"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn zip(extra: Option<&str>) -> Result<Vec<u8>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for name in [
            EXE,
            "server/static/index.html",
            "server/static/app.js",
            "server/static/login.html",
        ]
        .into_iter()
        .chain(extra)
        {
            writer.start_file(name, SimpleFileOptions::default())?;
            writer.write_all(b"fixture")?;
        }
        Ok(writer.finish()?.into_inner())
    }

    #[test]
    fn stages_only_verified_application_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let runtime = "a".repeat(64);
        for invalid in [
            "cases.sqlite3",
            "server/static/../app.js",
            "server/static/APP.js",
            "credentials.key",
        ] {
            assert!(stage_package(temp.path(), "1.0.91", &runtime, &zip(Some(invalid))?).is_err());
            assert!(!temp.path().join("pending").exists());
        }
        stage_package(temp.path(), "1.0.91", &runtime, &zip(None)?)?;
        assert_eq!(
            fs::read_to_string(temp.path().join("pending"))?.trim(),
            "1.0.91"
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("versions/1.0.91/runtime-id"))?,
            runtime
        );
        Ok(())
    }
}
