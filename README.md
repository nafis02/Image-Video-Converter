# Media Converter

A small Windows app for converting crew photos and videos. Everything runs offline on your PC.

- **Images:** HEIC (iPhone), JPG, PNG, WebP, BMP, GIF, TIFF, AVIF → JPG, JPEG, PNG, WebP, BMP, TIFF, GIF, ICO, AVIF
- **Videos:** MOV, 3GP, AVI, WMV, MKV, WebM, M4V, MTS and more → MP4 (H.264 + AAC)
- Converted files are saved next to the originals, or in a folder you choose.

Built with Rust and [Tauri](https://tauri.app). The actual conversion is done by a bundled copy of [FFmpeg](https://ffmpeg.org).

## Getting the .exe (no setup on your PC)

1. Create a free GitHub account and a new **private** repository.
2. Upload all the files in this folder to it (keep the folder structure, including `.github`).
3. Open the repository's **Actions** tab. The "Build Windows app" job starts by itself (about 10–15 minutes the first time).
4. When it shows a green check, open it and download **Media-Converter-Windows** at the bottom.

Inside you'll find:

- `Media-Converter-Portable.zip`: unzip anywhere and run **Media Converter.exe**. No install needed. Keep `ffmpeg.exe` in the same folder.
- `Media-Converter-Setup.exe`: a normal installer that adds a Start menu shortcut.

Every time you change a file in the repository, GitHub builds a new version automatically.

## First run on a new PC

Windows may say **"Windows protected your PC"** because the app isn't signed with a paid certificate. Click **More info → Run anyway**. This only happens once.

The app needs Microsoft WebView2, which is already part of Windows 10 and 11.

## Building on your own PC (optional)

Install [Rust](https://rustup.rs), [Node.js](https://nodejs.org), and the "Desktop development with C++" tools from Visual Studio Build Tools. Put `ffmpeg.exe` at `src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe`, then run:

```
npm install
npx tauri build
```

## Project layout

```
src/index.html            the app window (interface)
src-tauri/src/main.rs     connects the window to the converter
src-tauri/src/engine.rs   all conversion logic (runs ffmpeg)
src-tauri/tauri.conf.json app name, window size, icon, bundled ffmpeg
.github/workflows/        automatic Windows build on GitHub
```

## License note

FFmpeg builds that include x264 are GPL-licensed. That's fine for using the app inside your company. If you ever sell or publicly distribute the app, check FFmpeg's license terms first.
