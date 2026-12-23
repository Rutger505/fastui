//! Latest GitHub release: its manifest (`update.json`, written by .github/workflows/release.yml)
//! and installing its binary. Plain downloads via `releases/latest/download`, no API quota.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use super::{installed_commit, is_sha, short};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Silence this long during a download = dead connection.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Release {
    /// Tag, `v<n>`.
    pub version: String,
    /// Full sha of the commit it was built from.
    pub commit: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

impl Release {
    pub fn parse(json: &str) -> Result<Self> {
        let mut r: Self = serde_json::from_str(json).context("parse release manifest")?;
        if !is_sha(&r.commit) {
            bail!("release manifest: bad commit {:?}", r.commit);
        }
        r.commit.make_ascii_lowercase();
        r.sha256.make_ascii_lowercase();
        Ok(r)
    }

    /// `v12 (0123456)`
    pub fn label(&self) -> String {
        format!("{} ({})", self.version, short(&self.commit))
    }
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .user_agent(concat!("fastui/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("HTTP client")
}

pub async fn latest(manifest_url: &str) -> Result<Release> {
    let res = client()?
        .get(manifest_url)
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("GET {manifest_url}"))?;
    match res.status() {
        StatusCode::NOT_FOUND => bail!("no release published yet ({manifest_url})"),
        s if !s.is_success() => bail!("GET {manifest_url}: HTTP {s}"),
        _ => {}
    }
    let release = Release::parse(&res.text().await.with_context(|| format!("read {manifest_url}"))?)?;
    debug!(version = %release.version, commit = short(&release.commit), "latest release");
    Ok(release)
}

/// Downloads next to `bin` (same filesystem), checks it and that it runs here, then renames it over
/// `bin`: a bad download or a binary this system can't load never replaces a working one.
pub async fn install(release: &Release, bin: &Path) -> Result<()> {
    let dir = bin.parent().with_context(|| format!("{} has no directory", bin.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let part = Part(dir.join(".fastui.new"));
    download(release, &part.0).await?;
    let commit = installed_commit(&part.0).await.context("the downloaded binary doesn't run here")?;
    if commit != release.commit {
        bail!("downloaded build is {}, the release says {}", short(&commit), short(&release.commit));
    }
    std::fs::rename(&part.0, bin).with_context(|| format!("replace {}", bin.display()))?;
    info!(version = %release.version, bin = %bin.display(), "release installed");
    Ok(())
}

/// Temporary download, removed unless it was renamed into place.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        match std::fs::remove_file(&self.0) {
            Ok(()) => debug!(path = %self.0.display(), "partial download removed"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!("remove {}: {e}", self.0.display()),
        }
    }
}

async fn download(release: &Release, to: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let t = Instant::now();
    let url = &release.url;
    debug!(%url, size = release.size, "downloading release");
    let mut res = client()?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("GET {url}"))?;
    let mut file = std::fs::File::create(to).with_context(|| format!("create {}", to.display()))?;
    let (mut hash, mut size) = (Sha256::new(), 0u64);
    while let Some(chunk) = res.chunk().await.with_context(|| format!("read {url}"))? {
        size += chunk.len() as u64;
        if size > release.size {
            bail!("{url}: larger than the {} bytes in the manifest", release.size);
        }
        hash.update(&chunk);
        file.write_all(&chunk).with_context(|| format!("write {}", to.display()))?;
    }
    let sha256: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if size != release.size || sha256 != release.sha256 {
        bail!("{url}: got {size} bytes, sha256 {sha256}; expected {} bytes, {}", release.size, release.sha256);
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o755)).with_context(|| format!("chmod {}", to.display()))?;
    file.sync_all().with_context(|| format!("sync {}", to.display()))?;
    info!(version = %release.version, size, elapsed_ms = t.elapsed().as_millis() as u64, "release downloaded and verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const A: &str = "0123456789abcdef0123456789abcdef01234567";
    const B: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// Serves `body` once over HTTP; returns its url.
    async fn serve(body: Vec<u8>) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = [0; 4096];
            let _ = s.read(&mut buf).await.unwrap();
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
            s.write_all(head.as_bytes()).await.unwrap();
            let _ = s.write_all(&body).await;
        });
        format!("http://{addr}/fastui")
    }

    /// A fake fastui answering `--build-commit` with `commit`, and its release.
    async fn fake(commit: &str) -> Release {
        let body = format!("#!/bin/sh\necho {commit}\n").into_bytes();
        let sha256 = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
        let size = body.len() as u64;
        Release { version: "v2".into(), commit: A.into(), url: serve(body).await, sha256, size }
    }

    fn installed() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin/fastui");
        std::fs::create_dir(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "old").unwrap();
        (dir, bin)
    }

    fn untouched(bin: &Path) -> bool {
        std::fs::read_to_string(bin).unwrap() == "old" && std::fs::read_dir(bin.parent().unwrap()).unwrap().count() == 1
    }

    #[test]
    fn parses_manifest() {
        let json = |commit: &str| format!(r#"{{"version":"v3","commit":"{commit}","url":"https://x/fastui","sha256":"AB","size":5}}"#);
        let r = Release::parse(&json(&A.to_uppercase())).unwrap();
        assert_eq!((r.commit.as_str(), r.sha256.as_str(), r.size), (A, "ab", 5));
        assert_eq!(r.label(), "v3 (0123456)");
        assert!(Release::parse(&json("abc")).is_err());
        assert!(Release::parse("Not Found").is_err());
    }

    /// One test on purpose: a parallel fork can hold the new file open for writing (ETXTBSY on exec).
    #[tokio::test]
    async fn only_a_good_download_replaces_the_binary() {
        let (_dir, bin) = installed();
        let wrong_hash = Release { sha256: "00".into(), ..fake(A).await };
        assert!(install(&wrong_hash, &bin).await.is_err());
        assert!(untouched(&bin));
        let real = fake(A).await;
        let truncated = Release { size: real.size + 1, ..real };
        assert!(install(&truncated, &bin).await.is_err());
        assert!(untouched(&bin));
        assert!(install(&fake(B).await, &bin).await.is_err(), "built from another commit");
        assert!(untouched(&bin));
        install(&fake(A).await, &bin).await.unwrap();
        assert_eq!(installed_commit(&bin).await.unwrap(), A);
        assert_eq!(std::fs::read_dir(bin.parent().unwrap()).unwrap().count(), 1);
    }
}
