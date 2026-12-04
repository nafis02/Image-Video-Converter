// Hide the console window in release builds
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;

use engine::{Caps, Control, Done, Job, Progress};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::State;
use tauri_plugin_dialog::DialogExt;

#[derive(Serialize)]
struct FileEntry {
    path: String,
    name: String,
    size: u64,
}

fn entries(paths: Vec<std::path::PathBuf>) -> Vec<FileEntry> {
    paths
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| FileEntry {
            size: std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
            name: p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            path: p.to_string_lossy().to_string(),
        })
        .collect()
}

const IMAGE_EXT: &[&str] = &["heic", "heif", "jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff", "ico", "avif", "jfif"];
const VIDEO_EXT: &[&str] = &["mov", "3gp", "3g2", "mp4", "m4v", "avi", "wmv", "mkv", "webm", "mts", "m2ts", "mpg", "mpeg", "flv"];

/// Opens the Windows file picker and returns the chosen files.
#[tauri::command]
async fn pick_files(app: tauri::AppHandle, kind: String) -> Vec<FileEntry> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (label, exts) = if kind == "video" { ("Videos", VIDEO_EXT) } else { ("Images", IMAGE_EXT) };
    app.dialog()
        .file()
        .add_filter(label, exts)
        .add_filter("All files", &["*"])
        .pick_files(move |files| {
            let _ = tx.send(files);
        });
    let files = rx.await.ok().flatten().unwrap_or_default();
    entries(files.into_iter().filter_map(|f| f.into_path().ok()).collect())
}

/// Opens a folder picker for the output folder.
#[tauri::command]
async fn pick_folder(app: tauri::AppHandle) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |f| {
        let _ = tx.send(f);
    });
    rx.await.ok().flatten().and_then(|f| f.into_path().ok()).map(|p| p.to_string_lossy().to_string())
}

/// Size and name for files dropped onto the window.
#[tauri::command]
fn file_info(paths: Vec<String>) -> Vec<FileEntry> {
    entries(paths.into_iter().map(std::path::PathBuf::from).collect())
}

#[tauri::command]
async fn capabilities() -> Caps {
    tauri::async_runtime::spawn_blocking(engine::caps).await.unwrap_or_default()
}

#[tauri::command]
async fn convert(job: Job, on_progress: Channel<Progress>, state: State<'_, Control>) -> Result<Done, String> {
    let ctl = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        engine::convert(&job, &ctl, &|p| {
            let _ = on_progress.send(p);
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel(state: State<'_, Control>) {
    state.cancel();
}

/// Opens File Explorer with the converted file selected.
#[tauri::command]
fn show_in_folder(path: String) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg("/select,").arg(&path).spawn();
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::path::Path::new(&path).parent() {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Control::default())
        .invoke_handler(tauri::generate_handler![
            pick_files,
            pick_folder,
            file_info,
            capabilities,
            convert,
            cancel,
            show_in_folder
        ])
        .run(tauri::generate_context!())
        .expect("error while running the app");
}
