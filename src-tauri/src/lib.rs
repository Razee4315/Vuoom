//! Vuoom desktop app shell. The webview is the cockpit; Rust is the engine.
//!
//! This thin Tauri layer manages the recording [`session::Session`] and registers the
//! command surface in [`commands`] (record/preview/export/annotations). See
//! `docs/02-Architecture.md`.

mod audio;
mod bundle;
mod camera;
mod captions;
mod commands;
mod diagnostics;
#[cfg_attr(target_os = "macos", path = "macos/displays.rs")]
mod displays;
mod drag_wall;
mod frame_store;
mod hotkey;
mod live_preview;
#[cfg(target_os = "macos")]
#[path = "macos/window.rs"]
mod mac_window;
mod mp4;
mod prefs;
mod region_border;
mod sample;
mod session;
mod window_track;
mod windows_ext;
#[cfg_attr(target_os = "macos", path = "macos/windows_list.rs")]
mod windows_list;
mod zoom_chord;

#[cfg(all(test, target_os = "macos"))]
#[path = "macos/e2e.rs"]
mod macos_e2e;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tauri::Manager;
use tracing_appender::non_blocking::WorkerGuard;

/// Keeps the non-blocking file-log worker thread alive for the whole process.
/// Dropping the guard flushes and shuts the writer down, so we park it here for
/// the app's lifetime rather than in a local that would drop at end of `setup`.
static LOG_GUARD: OnceLock<WorkerGuard> = OnceLock::new();

/// Wire up `tracing` before anything interesting happens.
///
/// Two sinks: stderr (visible under `cargo run` / a console build) and a rotating
/// daily file under `log_dir`, the latter matters because release builds set
/// `windows_subsystem = "windows"` and have no console, so every engine
/// `tracing::warn!` would otherwise vanish. Level honors `RUST_LOG`; the default
/// is info for the Vuoom crates and warn for everything else. Uses `try_init`, so
/// a second call (e.g. from a test harness) is a harmless no-op.
fn init_logging(log_dir: PathBuf) {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(
            "warn,vuoom=info,vuoom_lib=info,vuoom_capture=info,vuoom_input=info,\
             vuoom_zoom=info,vuoom_render=info,vuoom_encode=info,vuoom_project=info,\
             vuoom_preview=info",
        )
    });

    // Best-effort file sink: if the log dir can't be created (or the appender can't be
    // built) we still keep stderr rather than losing diagnostics outright. Option<Layer>
    // is itself a Layer, so a `None` here is simply a no-op in the stack below.
    //
    // Daily rotation with `max_log_files` so the history is bounded: the appender prunes the
    // oldest files as it rolls over, keeping roughly the last week instead of growing forever.
    let file_layer = std::fs::create_dir_all(&log_dir).ok().and_then(|()| {
        tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("vuoom.log")
            .max_log_files(7)
            .build(&log_dir)
            .ok()
            .map(|appender| {
                let (writer, guard) = tracing_appender::non_blocking(appender);
                let _ = LOG_GUARD.set(guard);
                fmt::layer().with_ansi(false).with_writer(writer)
            })
    });

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .with(file_layer)
        .try_init();

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Vuoom starting");
}

/// Lazily-booted engine, held as Tauri managed state.
///
/// Starting the engine (GPU compositor + preview WebSocket server) takes real time, so it
/// boots on a background thread while the window paints its launch splash. Until it's
/// ready, commands fail with the sentinel `"engine-starting"`, which the frontend retries.
pub struct Engine(Arc<OnceLock<Result<session::Session, String>>>);

impl Engine {
    /// The booted session, an `"engine-starting"` retry hint, or the boot error.
    pub fn session(&self) -> Result<&session::Session, String> {
        match self.0.get() {
            None => Err("engine-starting".into()),
            Some(Ok(s)) => Ok(s),
            Some(Err(e)) => Err(format!("engine failed to start: {e}")),
        }
    }
}

/// System-tray icon with a small Open / Quit menu.
fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::TrayIconBuilder;

    let show = MenuItem::with_id(app, "show", "Open Vuoom", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Vuoom", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut tray = TrayIconBuilder::new().menu(&menu).tooltip("Vuoom");
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.on_menu_event(|app, event| match event.id.as_ref() {
        "show" => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }
        // Through the window, so unsaved work and a running export get their question.
        "quit" => match app.get_webview_window("main") {
            Some(w) => {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
                if w.close().is_err() {
                    app.exit(0);
                }
            }
            None => app.exit(0),
        },
        _ => {}
    })
    .build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // A copy of Vuoom started only to answer "is Screen Recording on?" (see
    // `commands::screen_access_fresh`): say so with the exit code before anything opens.
    #[cfg(target_os = "macos")]
    if std::env::args().any(|a| a == commands::PROBE_SCREEN_ARG) {
        std::process::exit(i32::from(!vuoom_capture::screen_access()));
    }

    // Per-monitor DPI awareness must be set before any window exists, so the capture crop
    // and cursor coordinates are in true physical pixels on scaled displays.
    let _ = vuoom_input::set_per_monitor_aware_v2();

    // Route worker-thread panics to the log, release builds set `windows_subsystem =
    // "windows"` and have no console, so an un-hooked panic on the capture/drain/preview
    // threads would vanish silently. Chain to the previous hook so the default stderr
    // message still prints. Events emitted before the subscriber is installed (inside
    // `.setup()`) go nowhere, which is acceptable for a crash this early.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info.location().map_or_else(
            || "unknown".to_string(),
            |l| format!("{}:{}", l.file(), l.line()),
        );
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        tracing::error!(location = %loc, "thread panicked: {msg}");
        prev_hook(info);
    }));

    let app = tauri::Builder::default()
        // Single-instance must be registered first (documented requirement). A second
        // launch fires this callback in the running instance, instead of spinning up a
        // rival that would race on the shared %TEMP%/vuoom-recovery store, then exits.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init());
    // The Store updates its own copy.
    #[cfg(not(feature = "store"))]
    let app = app.plugin(tauri_plugin_updater::Builder::new().build());
    app.on_window_event(|window, event| {
        // Only once the window is really going: a close can still be called off (the
        // editor asks about unsaved work and a running export).
        if let tauri::WindowEvent::Destroyed = event {
            if let Ok(session) = window.state::<Engine>().session() {
                session.invalidate_devices();
                session.cancel_export();
            }
        }
    })
    .setup(|app| {
        // Stand logging up first so engine-boot warnings are captured (see `log_dir`).
        let log_dir = log_dir(app.handle());
        // Note a previous run that was cut short (the UI offers a diagnostics report).
        app.manage(diagnostics::LastRun::begin(&log_dir));
        init_logging(log_dir);

        // Boot the engine off the main thread: blocking here would stall the event
        // loop and the launch splash would never paint.
        let cell: Arc<OnceLock<Result<session::Session, String>>> = Arc::new(OnceLock::new());
        app.manage(Engine(Arc::clone(&cell)));
        app.manage(hotkey::RecordingHotkey::default());
        app.manage(commands::BorderState::default());
        std::thread::spawn(move || {
            let _ = cell.set(session::Session::new());
            #[cfg(all(windows, feature = "store"))]
            vuoom_capture::ask_for_borderless();
        });
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.maximize();
            // The editor stays visible to screen capture: excluding it for good made every
            // screenshot the user took of Vuoom a black rectangle. The record flow hides
            // it from capture for exactly as long as a recording is being set up or made
            // (`enter_overlay`), and `restore_editor` lets capture see it again.
        }
        build_tray(app.handle())?;
        Ok(())
    })
    .invoke_handler(tauri::generate_handler![
        commands::preview_port,
        commands::engine_health,
        commands::diagnostics,
        commands::log_folder,
        commands::last_run_cut_short,
        commands::mark_clean_exit,
        commands::start_recording,
        commands::set_record_paused,
        commands::seek,
        commands::export_gif,
        commands::export_webp,
        commands::export_mp4,
        commands::cancel_export,
        commands::captions_status,
        commands::generate_captions,
        commands::cancel_captions,
        commands::add_caption,
        commands::set_caption_text,
        commands::set_caption_range,
        commands::delete_caption,
        commands::clear_captions,
        commands::set_caption_style,
        commands::export_srt,
        commands::add_text,
        commands::add_arrow,
        commands::add_stroke,
        commands::update_stroke,
        commands::add_box,
        commands::add_ellipse,
        commands::add_highlighter,
        commands::add_mask,
        commands::add_spotlight,
        commands::set_crop,
        commands::plan_zoom_auto,
        commands::list_displays,
        commands::list_windows,
        commands::list_annotations,
        commands::clip_state,
        commands::set_project_name,
        commands::rename_project_bundle,
        commands::set_show_clicks,
        commands::set_click_style,
        commands::set_motion_blur,
        commands::set_take_defaults,
        commands::set_show_keys,
        commands::set_frame_preset,
        commands::set_background_preset,
        commands::set_frame_style,
        commands::set_background_custom,
        commands::set_background_image,
        commands::set_trim,
        commands::auto_speed,
        commands::clear_speed,
        commands::add_speed,
        commands::update_speed,
        commands::delete_speed,
        commands::add_cut,
        commands::update_cut,
        commands::delete_cut,
        commands::add_zoom,
        commands::add_zoom_aimed,
        commands::update_zoom,
        commands::set_zoom_focus,
        commands::set_zoom_style,
        commands::delete_zoom,
        commands::clear_zooms,
        commands::estimate_gif,
        commands::estimate_webp,
        commands::copy_export_to_clipboard,
        commands::update_text,
        commands::update_arrow,
        commands::update_box,
        commands::set_annotation_color,
        commands::set_annotation_style,
        commands::set_annotation_opacity,
        commands::set_highlight_shape,
        commands::set_arrow_style,
        commands::add_step,
        commands::load_sample,
        commands::set_append_take,
        commands::set_mask_pixelate,
        commands::update_annotation_range,
        commands::set_annotation_fades,
        commands::persist_edits,
        commands::duplicate_annotation,
        commands::paste_annotations,
        commands::reorder_annotation,
        commands::delete_annotation,
        commands::undo,
        commands::redo,
        commands::enter_overlay,
        commands::enter_stopbar,
        commands::finish_recording,
        commands::cancel_record_flow,
        commands::show_region_border,
        commands::set_region,
        commands::set_zoom_amount,
        commands::set_live_preview,
        commands::set_hotkeys,
        commands::default_save_dir,
        commands::next_save_path,
        commands::open_folder,
        commands::thumbnails,
        commands::set_capture_fps,
        commands::set_capture_cursor,
        commands::set_cursor_style,
        commands::pointer_picture,
        commands::list_audio_devices,
        commands::set_capture_audio,
        commands::set_mic_check,
        commands::audio_levels,
        commands::audio_track,
        commands::set_audio_track,
        commands::set_audio_cleanup,
        commands::list_cameras,
        commands::set_capture_camera,
        commands::set_camera_preview,
        commands::camera_preview_frame,
        commands::set_camera_overlay,
        commands::set_panel_size,
        commands::save_project_bundle,
        commands::open_project_bundle,
        commands::check_recovery,
        commands::take_at_risk,
        commands::recover_session,
        commands::recovery_storage,
        commands::clear_recovery_storage,
        commands::permissions,
        commands::request_permission,
        prefs::get_pref,
        prefs::set_pref,
    ])
    .build(tauri::generate_context!())
    .expect("error while building tauri application")
    .run(|app, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            // An export cut off by the exit gets a moment to remove its unfinished file.
            if let Ok(session) = app.state::<Engine>().session() {
                session.cancel_export();
                session::wait_for_exports(std::time::Duration::from_secs(2));
            }
            diagnostics::end_run(&log_dir(app));
        }
    });
}

/// The log folder as other programs see it. Windows keeps the Store app's files in a folder of
/// their own, and only shows them to the app under the usual path.
fn visible_log_dir(app: &tauri::AppHandle) -> PathBuf {
    let dir = log_dir(app);
    #[cfg(all(windows, feature = "store"))]
    if let Some(real) = packaged_path(&dir).filter(|p| p.is_dir()) {
        return real;
    }
    dir
}

/// Where a file under %LOCALAPPDATA% really is for an app from the Store.
#[cfg(all(windows, feature = "store"))]
fn packaged_path(path: &std::path::Path) -> Option<PathBuf> {
    use windows::core::PWSTR;
    use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;

    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: the buffer outlives the call and `len` is its size.
    let status = unsafe { GetCurrentPackageFamilyName(&mut len, Some(PWSTR(name.as_mut_ptr()))) };
    if status.0 != 0 {
        return None;
    }
    let family = String::from_utf16_lossy(name.get(..len.checked_sub(1)? as usize)?);
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    let inside = path.strip_prefix(&local).ok()?;
    let root = local.join("Packages").join(family);
    Some(root.join("LocalCache").join("Local").join(inside))
}

/// Where the daily logs go: the OS app-log dir (Windows:
/// `%LOCALAPPDATA%\dev.vuoom.desktop\logs`), else a `logs/` dir under the working dir.
fn log_dir(app: &tauri::AppHandle) -> PathBuf {
    app.path()
        .app_log_dir()
        .unwrap_or_else(|_| PathBuf::from("logs"))
}
