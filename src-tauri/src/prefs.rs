//! Durable key/value preferences, stored as a flat JSON object in the app data dir.
//!
//! The frontend's first-run flags (e.g. "seen the welcome tour") lived in `localStorage`,
//! which does not survive reliably on every machine, the tour kept reappearing every
//! launch. These commands persist a small `prefs.json` on disk instead. Best-effort by
//! design: any IO/parse error is logged and treated as "no value" / a silent no-op rather
//! than surfaced to the user.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tauri::{AppHandle, Manager};

/// `app_data_dir()/prefs.json`, if the data dir can be resolved.
fn prefs_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join("prefs.json"))
}

/// Load the whole flat map (empty on any missing-file / parse error).
fn load(path: &Path) -> BTreeMap<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!("prefs.json parse failed, ignoring: {e}");
            BTreeMap::new()
        }),
        Err(_) => BTreeMap::new(), // not written yet, normal first run
    }
}

/// Read a stored preference; `None` if unset or unreadable.
#[tauri::command]
pub async fn get_pref(app: AppHandle, key: String) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || load(&prefs_path(&app)?).remove(&key))
        .await
        .ok()
        .flatten()
}

/// Write a preference. Best-effort: a failure to create the dir or write the file is logged
/// and swallowed (the frontend treats a lost write as "not seen yet", never an error).
#[tauri::command]
pub async fn set_pref(app: AppHandle, key: String, value: String) {
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = prefs_path(&app) else {
            tracing::warn!("set_pref: could not resolve app data dir; dropping {key}");
            return;
        };
        if let Err(e) = update(&path, key, value) {
            tracing::warn!("set_pref: write failed: {e}");
        }
    })
    .await;
}

fn update(path: &Path, key: String, value: String) -> std::io::Result<()> {
    use std::io::Write;
    static WRITER: Mutex<()> = Mutex::new(());
    let _guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load(path);
    map.insert(key, value);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", crate::session::unique_id()));
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, &map)?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_preference_updates_keep_both_keys() {
        let dir = std::env::temp_dir().join(format!("vuoom-prefs-{}", crate::session::unique_id()));
        let path = dir.join("prefs.json");
        std::thread::scope(|scope| {
            for key in ["welcome", "tour"] {
                let path = &path;
                scope.spawn(move || update(path, key.into(), "seen".into()).unwrap());
            }
        });
        assert_eq!(load(&path).len(), 2);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
