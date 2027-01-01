//! `.vuoom` project folders on disk: saving one without ever leaving a half-written project
//! behind, and turning a folder that can't be opened into a message a person can act on.
//! Copying the frames, audio and camera track themselves lives in `session`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use vuoom_project::Project;

/// What a project folder holds. A save swaps exactly these, the manifest last, so a folder
/// with a `project.json` always has the frames it describes.
const ENTRIES: [&str; 4] = ["frames", "audio", "camera", "project.json"];

/// Size and mtime alone miss a replacement copied with its timestamps preserved.
#[derive(PartialEq)]
struct FileStamp {
    bytes: u64,
    modified: std::time::SystemTime,
    volume: u64,
    id: u64,
    changed: i64,
    nanos: i64,
}

fn stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    let (volume, id, changed, nanos) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(windows)]
    let (volume, id, changed, nanos) = {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_SHARE_READ,
        };
        // Windows can defer timestamp updates until the last writer closes.
        let file = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(path)
            .ok()?;
        let handle = HANDLE(file.as_raw_handle());
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: file owns the live handle, and both outputs match the requested layouts.
        unsafe {
            GetFileInformationByHandle(handle, &mut info).ok()?;
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
            .ok()?;
        }
        let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (
            u64::from(info.dwVolumeSerialNumber),
            id,
            basic.ChangeTime,
            0,
        )
    };
    if id == 0 || changed == 0 {
        return None;
    }
    Some(FileStamp {
        bytes: meta.len(),
        modified: meta.modified().ok()?,
        volume,
        id,
        changed,
        nanos,
    })
}

/// Inputs to the media copy, keyed by their relative path in the finished bundle.
/// Take this snapshot *before* copying, so a later edit can't be mistaken for what was saved.
#[derive(PartialEq)]
pub struct MediaSource {
    src: PathBuf,
    clip_rev: u64,
    start_qpc: i64,
    files: BTreeMap<PathBuf, FileStamp>,
}

impl MediaSource {
    pub fn capture(src: &Path, clip_rev: u64, start_qpc: i64, project: &Project) -> Option<Self> {
        let mut files = BTreeMap::new();
        for name in ["frames.raw", "index.bin"] {
            files.insert(Path::new("frames").join(name), stamp(&src.join(name))?);
        }
        let mut optional = |folder: &str, name: &str| {
            let path = src.join(name);
            if path.try_exists().ok()? {
                files.insert(Path::new(folder).join(name), stamp(&path)?);
            }
            Some(())
        };
        optional("camera", vuoom_camera::FILE_NAME)?;
        for track in &project.audio {
            optional("audio", track.kind.file_name())?;
            if let Some(cleaned) = track.cleaned_file_name() {
                optional("audio", &cleaned)?;
            }
        }
        Some(Self {
            src: src.to_owned(),
            clip_rev,
            start_qpc,
            files,
        })
    }

    /// Check the entire set copied by write_bundle, including newly added tracks.
    fn saved_files(&self, dir: &Path) -> Option<BTreeMap<PathBuf, FileStamp>> {
        let mut files = BTreeMap::new();
        for folder in ["frames", "audio", "camera"] {
            let path = dir.join(folder);
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Ok(meta) if meta.is_dir() => {}
                _ => return None,
            }
            for entry in fs::read_dir(path).ok()? {
                let entry = entry.ok()?;
                let name = Path::new(folder).join(entry.file_name());
                if !self.files.contains_key(&name) {
                    return None;
                }
                files.insert(name, stamp(&entry.path())?);
            }
        }
        (files.len() == self.files.len()).then_some(files)
    }

    /// The staged files move with their parent directories, keeping their identities.
    pub fn staged(self, staging: &Path, dir: &Path) -> Option<SavedMedia> {
        let files = self.saved_files(staging)?;
        Some(SavedMedia {
            source: self,
            dir: dir.to_owned(),
            files,
        })
    }
}

/// Only the last successful save in this session can be reused.
pub struct SavedMedia {
    source: MediaSource,
    dir: PathBuf,
    files: BTreeMap<PathBuf, FileStamp>,
}

impl SavedMedia {
    pub fn matches(&self, dir: &Path, source: Option<&MediaSource>) -> bool {
        self.dir == dir
            && source == Some(&self.source)
            && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
            && fs::symlink_metadata(dir.join("project.json")).is_ok_and(|m| m.is_file())
            && sibling(dir, "swap").is_ok_and(|marker| {
                fs::symlink_metadata(marker)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
            && self.source.saved_files(dir).as_ref() == Some(&self.files)
    }
}

/// Headroom kept free on top of what a save or open writes (the same drive holds the OS,
/// the swap file and usually the recording store).
const SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// A folder next to `dir` named `<dir name>.<tag>`, e.g. `demo.vuoom.saving`.
pub fn sibling(dir: &Path, tag: &str) -> Result<PathBuf, String> {
    let Some(name) = dir.file_name() else {
        return Err("pick a folder to save the project in".into());
    };
    let mut name = name.to_os_string();
    name.push(format!(".{tag}"));
    Ok(dir.with_file_name(name))
}

/// A byte count the way a person reads it: MB under a gigabyte, GB above.
fn size_text(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else {
        format!("{:.1} GB", bytes as f64 / 1e9)
    }
}

/// Refuse a save or open that writes about `need` bytes to a drive with `free` bytes left,
/// before anything is written. `what` finishes the sentence "Not enough disk space to …".
pub fn check_space(free: u64, need: u64, what: &str) -> Result<(), String> {
    if free >= need.saturating_add(SPACE_MARGIN) {
        return Ok(());
    }
    let need = size_text(need);
    let free = size_text(free);
    Err(format!(
        "Not enough disk space to {what}: it needs about {need} and only {free} is free \
         on that drive. Free up some space and try again."
    ))
}

const INTERRUPTED: &str = "Vuoom couldn't finish an earlier save of this project. Close \
     anything that is using its folder and try again.";
const SAVE_FOLDER: &str = "Vuoom can't write to that folder. Choose another one.";

/// Whether `name` is one [`reserve_folder`] gives a folder beside `dir`. The record of a save
/// travels with a project's folder, so it may come from someone else: it must never be able to
/// point at anything but our own leftovers.
fn is_reserved(dir: &Path, name: &str, tag: &str) -> bool {
    let base = dir.file_name().unwrap_or_default().to_string_lossy();
    let id = name.strip_prefix(&format!("{base}.{tag}-"));
    let real = |path: PathBuf| std::fs::symlink_metadata(path).map_or(true, |m| m.is_dir());
    id.is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
        && real(dir.with_file_name(name))
}

/// Finish a save that was cut off between its renames (a power cut, Vuoom ended by force).
/// The new save was complete before the first of them, so going forward is always possible.
fn finish_swap(dir: &Path) -> Result<(), String> {
    let marker = sibling(dir, "swap")?;
    if !marker.try_exists().map_err(|_| SAVE_FOLDER)? {
        return Ok(());
    }
    let record = std::fs::read_to_string(&marker).map_err(|_| INTERRUPTED)?;
    // Written out in full before anything moved: a torn record means nothing had.
    let names: Vec<_> = record.split_terminator('\n').collect();
    let ([old, staging], true) = (names.as_slice(), record.ends_with('\n')) else {
        return std::fs::remove_file(&marker).map_err(|_| INTERRUPTED.into());
    };
    if !is_reserved(dir, old, "old") || !is_reserved(dir, staging, "saving") {
        tracing::warn!("ignoring a save record that names other folders");
        return Ok(());
    }
    let (old, staging) = (dir.with_file_name(old), dir.with_file_name(staging));
    if staging.join("project.json").is_file() {
        std::fs::create_dir_all(&old).map_err(|_| INTERRUPTED)?;
        // Frames are the first entry to be placed and the last to be taken back: while they
        // are in the staging folder, whatever `dir` holds is the earlier save.
        let placing = !staging.join("frames").exists();
        for name in ENTRIES.into_iter().filter(|_| !placing) {
            let (from, to) = (dir.join(name), old.join(name));
            if from.exists() && !to.exists() {
                std::fs::rename(from, to).map_err(|_| INTERRUPTED)?;
            }
        }
        std::fs::create_dir_all(dir).map_err(|_| INTERRUPTED)?;
        for name in ENTRIES {
            let from = staging.join(name);
            if from.exists() {
                std::fs::rename(from, dir.join(name)).map_err(|_| INTERRUPTED)?;
            }
        }
    }
    // The manifest goes last, so with it in place the new save is whole. The earlier one is
    // only deleted once the frames are seen to be there too.
    if !dir.join("project.json").is_file() || !dir.join("frames").is_dir() {
        return Err(INTERRUPTED.into());
    }
    std::fs::remove_file(&marker).map_err(|_| INTERRUPTED)?;
    let _ = std::fs::remove_dir_all(old);
    let _ = std::fs::remove_dir_all(staging);
    Ok(())
}

/// Versions before 2.9 kept the earlier save in `<name>.old` while swapping, with no record.
/// If one was cut off while still setting it aside, put the pieces back.
fn restore_legacy_backup(dir: &Path) {
    let Ok(old) = sibling(dir, "old") else {
        return;
    };
    let cut_off = dir.join("project.json").is_file()
        && !dir.join("frames").exists()
        && old.join("frames").is_dir();
    if cut_off {
        for name in ENTRIES {
            let (from, to) = (old.join(name), dir.join(name));
            if from.exists() && !to.exists() {
                let _ = std::fs::rename(from, to);
            }
        }
        let _ = std::fs::remove_dir(old); // only if nothing is left in it
    }
}

/// Create a folder of our own beside `dir`, named `<dir name>.<tag>-<id>`: never one that is
/// already there, whoever made it.
pub fn reserve_folder(dir: &Path, tag: &str) -> Result<PathBuf, String> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|_| SAVE_FOLDER)?;
    }
    loop {
        let path = sibling(dir, &format!("{tag}-{:x}", crate::session::short_id()))?;
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(SAVE_FOLDER.into()),
        }
    }
}

/// Move a fully written project from `staging` into `dir`, replacing whatever an earlier
/// save left there. Entries move one at a time (renames on one drive: milliseconds, and
/// they work while the folder is open in Explorer), the manifest last. If a move fails,
/// the earlier save is put back. A failed rollback keeps both folders.
pub fn swap_in(staging: &Path, dir: &Path) -> Result<(), String> {
    if !staging.join("frames").is_dir() || !staging.join("project.json").is_file() {
        return Err(SAVE_FOLDER.into());
    }
    finish_swap(dir)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("save folder: {e}"))?;
    let old = reserve_folder(dir, "old")?;
    let marker = sibling(dir, "swap")?;
    // On record before even the first entry moves, so `finish_swap` can pick it up.
    let mut record = std::fs::File::create_new(&marker).map_err(|_| {
        let _ = std::fs::remove_dir(&old);
        INTERRUPTED
    })?;
    use std::io::Write;
    let name = |p: &Path| {
        let name = p.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    };
    let written =
        writeln!(record, "{}\n{}", name(&old), name(staging)).and_then(|()| record.sync_all());
    drop(record);
    if written.is_err() {
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_dir(&old);
        return Err(SAVE_FOLDER.into());
    }
    let moved = move_entries(staging, dir, &old);
    if moved.is_ok() {
        std::fs::remove_file(marker).map_err(|_| INTERRUPTED)?;
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::remove_dir_all(staging);
    } else if std::fs::remove_dir(&old).is_ok() {
        // An empty backup means rollback succeeded. Keep an incomplete one intact.
        let _ = std::fs::remove_file(marker);
        let _ = std::fs::remove_dir_all(staging);
    }
    moved
}

fn move_entries(staging: &Path, dir: &Path, old: &Path) -> Result<(), String> {
    let mut aside = Vec::new();
    for name in ENTRIES {
        let from = dir.join(name);
        if !from.exists() {
            continue;
        }
        if let Err(e) = std::fs::rename(&from, old.join(name)) {
            restore(old, dir, &aside);
            return Err(format!("couldn't replace the earlier save ({name}): {e}"));
        }
        aside.push(name);
    }
    let mut placed = Vec::new();
    for name in ENTRIES {
        let from = staging.join(name);
        if !from.exists() {
            continue;
        }
        if let Err(e) = std::fs::rename(&from, dir.join(name)) {
            // Back into the staging folder, never deleted: cut off in here, one whole save has
            // to be left for `finish_swap` to find.
            let taken_back = placed
                .iter()
                .rev()
                .all(|name: &&str| std::fs::rename(dir.join(name), staging.join(name)).is_ok());
            if taken_back {
                restore(old, dir, &aside);
            }
            return Err(format!(
                "couldn't move the new save into place ({name}): {e}"
            ));
        }
        placed.push(name);
    }
    Ok(())
}

/// Put entries that were moved aside back into `dir` (best effort, each one a rename).
fn restore(old: &Path, dir: &Path, names: &[&str]) {
    for name in names {
        let _ = std::fs::rename(old.join(name), dir.join(name));
    }
}

/// Read a project folder's manifest, saying in plain words why a folder can't be opened.
pub fn read_manifest(dir: &Path) -> Result<Project, String> {
    if !dir.is_dir() {
        let shown = dir.display();
        return Err(format!("This project folder no longer exists: {shown}"));
    }
    finish_swap(dir)?;
    restore_legacy_backup(dir);
    let json = match std::fs::read_to_string(dir.join("project.json")) {
        Ok(json) => json,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing_manifest(dir)),
        Err(e) => return Err(format!("Couldn't read this project's file: {e}")),
    };
    let parsed = Project::from_json(&json);
    parsed.map_err(|e| format!("This project's file is damaged ({e})."))
}

/// Why a folder without a `project.json` can't be opened, and where the earlier save is if
/// a save was cut off while swapping in.
fn missing_manifest(dir: &Path) -> String {
    let earlier = sibling(dir, "old")
        .ok()
        .filter(|old| old.join("project.json").is_file());
    if let Some(old) = earlier {
        return format!(
            "This project wasn't saved completely. The earlier save is intact in \"{}\", \
             open that folder instead.",
            old.display()
        );
    }
    if dir.join("frames").exists() {
        "This project wasn't saved completely: its project file is missing.".into()
    } else {
        "This folder isn't a Vuoom project (it has no project file).".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use vuoom_project::SourceInfo;

    /// A fresh, empty parent folder for one test.
    fn tmp_root(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("vuoom-bundle-{tag}-{n}-{seq}"));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn only_unchanged_media_from_this_clip_and_save_can_be_reused() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("take");
        let dir = root.path().join("demo.vuoom");
        let staging = reserve_folder(&dir, "saving").unwrap();
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: 64,
            height: 32,
            fps: 30.0,
            duration: 2.0,
        });
        project.audio.push(vuoom_project::AudioTrack::new(
            vuoom_project::AudioKind::Mic,
        ));
        for name in ["frames.raw", "index.bin"] {
            put(&src.join(name), "source");
            put(&staging.join("frames").join(name), "saved");
        }
        put(&src.join("mic.wav"), "sound");
        put(&staging.join("audio/mic.wav"), "sound");
        put(&staging.join("project.json"), "before");
        let capture = |project: &Project| MediaSource::capture(&src, 1, 42, project);
        let saved = capture(&project).unwrap().staged(&staging, &dir).unwrap();
        swap_in(&staging, &dir).unwrap();

        project.display_name = Some("after".into());
        let source = capture(&project);
        assert!(saved.matches(&dir, source.as_ref()));
        assert!(!saved.matches(&dir, None));
        assert!(!saved.matches(&root.path().join("copy.vuoom"), source.as_ref()));
        assert!(!saved.matches(&dir, MediaSource::capture(&src, 2, 42, &project).as_ref()));
        assert!(!saved.matches(&dir, MediaSource::capture(&src, 1, 43, &project).as_ref()));

        let marker = sibling(&dir, "swap").unwrap();
        put(&marker, "pending");
        assert!(!saved.matches(&dir, source.as_ref()));
        fs::remove_file(marker).unwrap();
        put(&src.join("mic.denoise.wav"), "clean");
        project.audio[0].denoise = true;
        assert!(!saved.matches(&dir, capture(&project).as_ref()));
        project.audio[0].denoise = false;
        put(&src.join(vuoom_camera::FILE_NAME), "camera");
        assert!(!saved.matches(&dir, capture(&project).as_ref()));
        fs::remove_file(src.join(vuoom_camera::FILE_NAME)).unwrap();
        assert!(saved.matches(&dir, capture(&project).as_ref()));

        // An external replacement can have the same size and last-write time.
        let raw = dir.join("frames/frames.raw");
        let modified = fs::metadata(&raw).unwrap().modified().unwrap();
        fs::rename(&raw, root.path().join("original")).unwrap();
        put(&raw, "other");
        fs::File::options()
            .write(true)
            .open(raw)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(!saved.matches(&dir, source.as_ref()));
    }

    #[test]
    fn sibling_appends_the_tag() {
        let dir = Path::new("C:/work/demo.vuoom");
        let s = sibling(dir, "saving").unwrap();
        assert_eq!(s, Path::new("C:/work/demo.vuoom.saving"));
    }

    #[test]
    fn space_check_passes_with_room_and_explains_a_refusal() {
        let roomy = check_space(10_000_000_000, 1_000_000_000, "save");
        assert!(roomy.is_ok());
        let low = check_space(300_000_000, 2_100_000_000, "save this project");
        let err = low.unwrap_err();
        assert!(err.contains("save this project"), "{err}");
        assert!(err.contains("2.1 GB"), "{err}");
        assert!(err.contains("300 MB"), "{err}");
        // The margin counts: exactly the size free is not enough.
        assert!(check_space(500, 500, "save").is_err());
    }

    /// Wherever a save is cut off between its renames, the next look at the folder finds the
    /// new save, whole.
    #[test]
    fn a_save_cut_off_at_any_point_is_finished() {
        // How many of the earlier save's entries were set aside, and of the new one's placed.
        for (aside, placed) in [(0, 0), (1, 0), (3, 0), (3, 1), (3, 2), (3, 3)] {
            let root = tmp_root("cut-off");
            let dir = root.join("demo.vuoom");
            let old = reserve_folder(&dir, "old").unwrap();
            let staging = reserve_folder(&dir, "saving").unwrap();
            assert_ne!(old, reserve_folder(&dir, "old").unwrap());
            let entries = ["frames/f", "audio/mic.wav", "project.json"];
            for (i, name) in entries.iter().enumerate() {
                let was = if i < aside { &old } else { &dir };
                // Setting aside finishes before placing starts.
                put(&was.join(name), "earlier");
                let new = if i < placed { &dir } else { &staging };
                put(&new.join(name), "new");
            }
            let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
            let record = format!("{}\n{}\n", name(&old), name(&staging));
            put(&sibling(&dir, "swap").unwrap(), &record);

            finish_swap(&dir).unwrap();

            for name in entries {
                assert_eq!(read(&dir.join(name)), "new", "{aside} {placed} {name}");
            }
            assert!(!old.exists() && !staging.exists());
            assert!(!sibling(&dir, "swap").unwrap().exists());
            finish_swap(&dir).unwrap(); // nothing left to do
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A project from someone else can come with a record of its own beside it.
    #[test]
    fn a_save_record_cannot_name_other_folders() {
        let root = tmp_root("foreign");
        let dir = root.join("demo.vuoom");
        put(&dir.join("frames/f"), "frames");
        put(&dir.join("project.json"), "p");
        put(&root.join("photos/a.jpg"), "photo");
        put(&root.join("demo.vuoom.old-1/notes"), "ours");
        let marker = sibling(&dir, "swap").unwrap();
        for record in [
            "photos\nphotos\n",
            "demo.vuoom.old-1\nphotos\n",
            "demo.vuoom.old-1\ndemo.vuoom.saving-1/../photos\n",
            "demo.vuoom.old-\ndemo.vuoom.saving-1\n",
        ] {
            put(&marker, record);
            finish_swap(&dir).unwrap();
            assert_eq!(read(&root.join("photos/a.jpg")), "photo", "{record}");
            assert_eq!(read(&root.join("demo.vuoom.old-1/notes")), "ours");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Whatever happens to the frames, the earlier save outlives a new one without them.
    #[test]
    fn the_earlier_save_is_kept_when_the_new_frames_are_missing() {
        let root = tmp_root("no-frames");
        let dir = root.join("demo.vuoom");
        put(&root.join("demo.vuoom.old-1/frames/f"), "earlier");
        put(&root.join("demo.vuoom.saving-2/project.json"), "new");
        put(
            &sibling(&dir, "swap").unwrap(),
            "demo.vuoom.old-1\ndemo.vuoom.saving-2\n",
        );
        assert!(finish_swap(&dir).is_err());
        assert_eq!(read(&root.join("demo.vuoom.old-1/frames/f")), "earlier");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_torn_record_or_a_legacy_backup_leaves_the_earlier_save() {
        let root = tmp_root("torn");
        let dir = root.join("demo.vuoom");
        put(&dir.join("frames/f"), "earlier");
        put(&dir.join("project.json"), "earlier");
        put(
            &sibling(&dir, "swap").unwrap(),
            "demo.vuoom.old-1\ndemo.vuo",
        );
        finish_swap(&dir).unwrap();
        assert_eq!(read(&dir.join("frames/f")), "earlier");
        assert!(!sibling(&dir, "swap").unwrap().exists());

        // 2.8 ended while it had only moved the frames aside.
        let old = sibling(&dir, "old").unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::rename(dir.join("frames"), old.join("frames")).unwrap();
        restore_legacy_backup(&dir);
        assert_eq!(read(&dir.join("frames/f")), "earlier");
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn swap_replaces_an_earlier_save_and_cleans_up() {
        let root = tmp_root("replace");
        let dir = root.join("demo.vuoom");
        put(&dir.join("frames/a.bin"), "old frames");
        put(&dir.join("audio/mic.wav"), "old audio");
        put(&dir.join("project.json"), "old");
        put(&dir.join("notes.txt"), "the user's own file");
        let staging = sibling(&dir, "saving").unwrap();
        put(&staging.join("frames/b.bin"), "new frames");
        put(&staging.join("project.json"), "new");

        swap_in(&staging, &dir).unwrap();

        assert_eq!(read(&dir.join("project.json")), "new");
        assert_eq!(read(&dir.join("frames/b.bin")), "new frames");
        assert!(!dir.join("frames/a.bin").exists());
        // The new save has no audio, so the earlier one's doesn't linger.
        assert!(!dir.join("audio").exists());
        assert_eq!(read(&dir.join("notes.txt")), "the user's own file");
        assert!(!staging.exists());
        assert!(!sibling(&dir, "old").unwrap().exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn swap_into_a_new_folder() {
        let root = tmp_root("fresh");
        let dir = root.join("first.vuoom");
        let staging = sibling(&dir, "saving").unwrap();
        put(&staging.join("frames/a.bin"), "frames");
        put(&staging.join("project.json"), "p");

        swap_in(&staging, &dir).unwrap();

        assert_eq!(read(&dir.join("project.json")), "p");
        assert!(!staging.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A file held open without delete sharing can't be renamed: the swap must fail and
    /// leave the earlier save exactly as it was.
    #[cfg(windows)]
    #[test]
    fn a_failed_swap_puts_the_earlier_save_back() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tmp_root("rollback");
        let dir = root.join("demo.vuoom");
        put(&dir.join("frames/a.bin"), "old frames");
        put(&dir.join("project.json"), "old");
        let staging = sibling(&dir, "saving").unwrap();
        put(&staging.join("frames/b.bin"), "new frames");
        put(&staging.join("project.json"), "new");

        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join("project.json"))
            .unwrap();
        let result = swap_in(&staging, &dir);
        drop(lock);

        assert!(result.is_err());
        assert_eq!(read(&dir.join("project.json")), "old");
        assert_eq!(read(&dir.join("frames/a.bin")), "old frames");
        assert!(!dir.join("frames/b.bin").exists());
        assert!(!sibling(&dir, "old").unwrap().exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_errors_say_what_is_wrong() {
        let root = tmp_root("manifest");

        let gone = read_manifest(&root.join("gone.vuoom")).unwrap_err();
        assert!(gone.contains("no longer exists"), "{gone}");

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = read_manifest(&empty).unwrap_err();
        assert!(err.contains("isn't a Vuoom project"), "{err}");

        let cut = root.join("cut.vuoom");
        put(&cut.join("frames/a.bin"), "frames");
        let err = read_manifest(&cut).unwrap_err();
        assert!(err.contains("wasn't saved completely"), "{err}");

        put(&sibling(&cut, "old").unwrap().join("project.json"), "{}");
        let err = read_manifest(&cut).unwrap_err();
        assert!(err.contains("cut.vuoom.old"), "{err}");

        let bad = root.join("bad.vuoom");
        put(&bad.join("project.json"), "{ not json");
        let err = read_manifest(&bad).unwrap_err();
        assert!(err.contains("damaged"), "{err}");

        let good = root.join("good.vuoom");
        let project = Project::new(SourceInfo {
            path: String::new(),
            width: 64,
            height: 32,
            fps: 30.0,
            duration: 2.0,
        });
        put(&good.join("project.json"), &project.to_json().unwrap());
        assert_eq!(read_manifest(&good).unwrap().source.width, 64);
        let _ = std::fs::remove_dir_all(&root);
    }
}
