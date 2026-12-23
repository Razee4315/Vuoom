//! Captions in the app: the speech model, downloaded once on first use and checked before
//! it is kept. The speech recognition itself runs in the `vuoom-captions` crate (see
//! `Session::generate_captions`).

use std::future::Future;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use vuoom_captions::{CANCELLED, MODEL};

/// What the user sees when the download can't reach the server.
const OFFLINE: &str =
    "Couldn't download the speech model. Check your internet connection and try again.";
/// What the user sees when the downloaded file isn't the model it should be.
const DAMAGED: &str = "The speech model didn't download correctly. Please try again.";

/// Where the speech model lives: `<app local data>/models/<file>`.
pub fn model_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("no app data folder: {e}"))?;
    Ok(dir.join("models").join(MODEL.file))
}

/// Whether the model is already downloaded (it is only ever kept whole and checked).
pub fn model_ready(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() == MODEL.bytes)
}

/// Download the model to `path`. `progress(done, total)` gets bytes as they arrive (once
/// per percent); setting `cancel` stops it with `Err(CANCELLED)`. The file is written
/// aside, checked against its SHA-256 and only then renamed into place.
pub async fn download(
    path: &Path,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
) -> Result<(), String> {
    let save_err = |e: std::io::Error| format!("couldn't save the speech model: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(save_err)?;
    }
    // reqwest is built without a TLS crypto provider (the updater shares it); install ring
    // unless something else already has.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // rustls 0.23.48 deprecates the ring provider (no post-quantum key exchange). It still
        // works for this plain HTTPS model download; moving to aws-lc-rs is a separate change.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("couldn't start the download: {e}"))?;
    let offline = |e: reqwest::Error| {
        tracing::warn!("model download failed: {e}");
        String::from(OFFLINE)
    };
    let mut res = unless_cancelled(client.get(MODEL.url).send(), cancel)
        .await?
        .and_then(reqwest::Response::error_for_status)
        .map_err(offline)?;

    if res.content_length().is_some_and(|size| too_large(0, size)) {
        return Err(DAMAGED.into());
    }
    let part = path.with_extension("bin.part");
    let mut file = std::fs::File::create(&part).map_err(save_err)?;
    let mut hasher = Sha256::new();
    let mut done = 0_u64;
    let mut shown = u64::MAX;
    let result = loop {
        let chunk = match unless_cancelled(res.chunk(), cancel).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break Ok(()),
            Ok(Err(e)) => break Err(offline(e)),
            Err(cancelled) => break Err(cancelled),
        };
        if too_large(done, chunk.len() as u64) {
            break Err(DAMAGED.into());
        }
        if let Err(e) = file.write_all(&chunk) {
            break Err(save_err(e));
        }
        hasher.update(&chunk);
        done += chunk.len() as u64;
        let percent = done * 100 / MODEL.bytes.max(1);
        if percent != shown {
            shown = percent;
            progress(done, MODEL.bytes);
        }
    };
    // On the disk for certain before it gets its name: that name is all `model_ready` goes by.
    let result = result.and_then(|()| file.sync_all().map_err(save_err));
    drop(file);
    let checked = result.and_then(|()| {
        let hash = format!("{:x}", hasher.finalize());
        if done == MODEL.bytes && hash == MODEL.sha256 {
            Ok(())
        } else {
            tracing::warn!("model download mismatch: {done} bytes, sha256 {hash}");
            Err(String::from(DAMAGED))
        }
    });
    let kept = checked.and_then(|()| std::fs::rename(&part, path).map_err(save_err));
    if kept.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    kept
}

/// Wait for `work`, but no longer than it takes to notice that `cancel` was set: a server that
/// doesn't answer would otherwise hold the Cancel button up until the connection times out.
async fn unless_cancelled<T>(
    work: impl Future<Output = T>,
    cancel: &AtomicBool,
) -> Result<T, String> {
    let mut work = std::pin::pin!(work);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_string());
        }
        if let Ok(done) = tokio::time::timeout(Duration::from_millis(200), work.as_mut()).await {
            return Ok(done);
        }
    }
}

/// Remove the model if it isn't the file that was downloaded any more.
pub fn discard_if_damaged(path: &Path) {
    let intact = || -> std::io::Result<bool> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        loop {
            match file.read(&mut buf)? {
                0 => break,
                n => hasher.update(&buf[..n]),
            }
        }
        Ok(format!("{:x}", hasher.finalize()) == MODEL.sha256)
    };
    // One that can't be read right now says nothing about what is in it.
    if matches!(intact(), Ok(false)) {
        tracing::warn!("the speech model is damaged, removing it");
        let _ = std::fs::remove_file(path);
    }
}

fn too_large(done: u64, next: u64) -> bool {
    next > MODEL.bytes.saturating_sub(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_oversized_headers_and_chunks_before_writing() {
        assert!(too_large(0, MODEL.bytes + 1));
        assert!(!too_large(MODEL.bytes - 1, 1));
        assert!(too_large(MODEL.bytes - 1, 2));
        assert!(too_large(1, u64::MAX));
    }

    #[test]
    fn cancel_is_noticed_while_the_server_says_nothing() {
        let cancel = AtomicBool::new(false);
        let started = std::time::Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancel.store(true, Ordering::Relaxed);
            });
            let silent = std::future::pending::<()>();
            let got = tauri::async_runtime::block_on(unless_cancelled(silent, &cancel));
            assert_eq!(got, Err(CANCELLED.to_string()));
        });
        assert!(started.elapsed() < Duration::from_secs(5));

        cancel.store(false, Ordering::Relaxed);
        let ready = tauri::async_runtime::block_on(unless_cancelled(async { 7 }, &cancel));
        assert_eq!(ready, Ok(7));
    }

    #[test]
    fn a_damaged_model_is_removed_and_fetched_again() {
        let path = std::env::temp_dir().join(format!("vuoom-model-{}.bin", std::process::id()));
        std::fs::write(&path, b"not the model").unwrap();
        discard_if_damaged(&path);
        assert!(!path.exists());
        discard_if_damaged(&path); // gone already: nothing to do
    }
}
