//! Download the complete, immutable CPU model bundle before publishing it.
//! Neither client construction nor inference ever initiates a download.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::inference::SUPPORTED;
use crate::error::{MakakooError, Result};

pub const MODEL: &str = "multilingual-e5-small-int8";
pub const DIM: usize = 384;
const REVISION: &str = "ccc66d3bcd826f577e26b9a4072cc5fe3a7ad6a3";

struct Artifact {
    name: &'static str,
    source: &'static str,
    sha256: &'static str,
}

impl Artifact {
    fn url(&self) -> String {
        format!(
            "https://huggingface.co/intfloat/multilingual-e5-small/resolve/{REVISION}/{}",
            self.source
        )
    }
}

const FILES: &[Artifact] = &[
    Artifact {
        name: "model.onnx",
        source: "onnx/model_qint8_avx512_vnni.onnx",
        sha256: "dd476dd0c2514e9b9be83aeb3853fac0763e0bdf4a71645407587d77c48a2d88",
    },
    Artifact {
        name: "tokenizer.json",
        source: "tokenizer.json",
        sha256: "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
    },
];

#[derive(Debug, Serialize)]
pub struct Status {
    pub installed: bool,
    pub model: &'static str,
    pub dim: usize,
    pub bytes: u64,
}

pub(super) fn directory(home: &Path) -> PathBuf {
    home.join("models").join(MODEL)
}

// Selection only checks file metadata. The first inference verifies the
// bytes before handing them to the native runtime.
pub(super) fn present(dir: &Path) -> bool {
    FILES.iter().all(|f| {
        dir.join(f.name)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    })
}

fn check(file: &Artifact, hash: Sha256) -> Result<()> {
    if hex::encode(hash.finalize()) != file.sha256 {
        return Err(MakakooError::invalid_input(format!(
            "local embedding SHA-256 mismatch: {}",
            file.name
        )));
    }
    Ok(())
}

pub(super) fn verify(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for file in FILES {
        let mut input = File::open(dir.join(file.name))?;
        let mut hash = Sha256::new();
        bytes += io::copy(&mut input, &mut hash)?;
        check(file, hash)?;
    }
    Ok(bytes)
}

pub fn status(home: &Path) -> Status {
    let dir = directory(home);
    let bytes = if SUPPORTED && present(&dir) {
        verify(&dir).ok()
    } else {
        None
    };
    Status {
        installed: bytes.is_some(),
        model: MODEL,
        dim: DIM,
        bytes: bytes.unwrap_or(0),
    }
}

#[derive(Serialize)]
pub struct Progress {
    pub event: &'static str,
    pub file: &'static str,
    pub bytes: u64,
    pub total: Option<u64>,
}

pub async fn install(home: &Path, mut progress: impl FnMut(Progress)) -> Result<()> {
    if !SUPPORTED {
        return Err(MakakooError::config(
            "local embeddings are unavailable in this build",
        ));
    }
    let dir = directory(home);
    if dir.try_exists()? {
        let bytes = verify(&dir)?;
        progress(Progress {
            event: "already_installed",
            file: MODEL,
            bytes,
            total: Some(bytes),
        });
        return Ok(());
    }

    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(1800))
        .build()?;
    download(home, |url| client.get(url).send(), progress).await
}

async fn download<F: std::future::Future<Output = reqwest::Result<reqwest::Response>>>(
    home: &Path,
    get: impl Fn(String) -> F,
    mut progress: impl FnMut(Progress),
) -> Result<()> {
    let dir = directory(home);
    let parent = home.join("models");
    fs::create_dir_all(&parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".e5-")
        .tempdir_in(&parent)?;
    let mut installed = 0;
    for file in FILES {
        let mut response = get(file.url()).await?.error_for_status()?;
        let total = response.content_length();
        let mut out = File::create(staging.path().join(file.name))?;
        let mut hash = Sha256::new();
        let mut bytes = 0;
        let mut next = 0;
        while let Some(chunk) = response.chunk().await? {
            bytes += chunk.len() as u64;
            if bytes > 150_000_000 {
                return Err(MakakooError::invalid_input(
                    "local embedding download exceeds size limit",
                ));
            }
            hash.update(&chunk);
            out.write_all(&chunk)?;
            if bytes >= next {
                progress(Progress {
                    event: "downloading",
                    file: file.name,
                    bytes,
                    total,
                });
                next = bytes + 1_048_576;
            }
        }
        check(file, hash)?;
        out.sync_all()?;
        installed += bytes;
        progress(Progress {
            event: "verified",
            file: file.name,
            bytes,
            total,
        });
    }
    fs::rename(staging.path(), dir)?;
    progress(Progress {
        event: "installed",
        file: MODEL,
        bytes: installed,
        total: Some(installed),
    });
    Ok(())
}

pub fn remove(home: &Path) -> Result<()> {
    let dir = directory(home);
    if !dir.try_exists()? {
        return Ok(());
    }
    if !dir.symlink_metadata()?.is_dir() {
        return Err(MakakooError::invalid_input(
            "expected a local embedding model directory",
        ));
    }
    // Also clean up the obsolete runtime archive from pre-static installations.
    for name in FILES.iter().map(|file| file.name).chain(["runtime.whl"]) {
        if let Err(e) = fs::remove_file(dir.join(name)) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
    }
    fs::remove_dir(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http;

    #[tokio::test]
    async fn bad_sha_refuses_bundle_and_cleans_staging() {
        let home = tempfile::tempdir().unwrap();
        let err = download(
            home.path(),
            |url| async move {
                assert!(url.contains(REVISION));
                Ok(http::Response::new("not an ONNX model").into())
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch: model.onnx"));
        assert_eq!(fs::read_dir(home.path().join("models")).unwrap().count(), 0);
        assert!(!status(home.path()).installed);
    }

    #[test]
    fn remove_is_idempotent_and_does_not_delete_other_models() {
        let home = tempfile::tempdir().unwrap();
        let dir = directory(home.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("model.onnx"), "partial").unwrap();
        fs::write(dir.join("runtime.whl"), "obsolete").unwrap();
        let other = home.path().join("models/other");
        fs::write(&other, "keep").unwrap();
        assert!(!present(&dir));
        remove(home.path()).unwrap();
        remove(home.path()).unwrap();
        assert!(other.exists());
        assert!(!dir.exists());
    }
}
