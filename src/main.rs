#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod media;
#[cfg(test)]
mod private_clipboard;
mod richtext;
mod store;

use eframe::egui;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("OPENCLIPSTORE_DIR") {
        return dir.into();
    }
    std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("OpenClipStore")
}

fn icon() -> egui::IconData {
    let ico = include_bytes!("../assets/icon.ico");
    let img = image::load_from_memory(ico)
        .expect("the icon is valid")
        .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(app::DEFAULT_WINDOW_SIZE)
            .with_min_inner_size([360.0, 320.0])
            .with_icon(icon()),
        // egui would flatten GIFs and ignore copied files, so we take over Ctrl+V.
        clipboard_shortcuts: false,
        ..Default::default()
    };
    eframe::run_native(
        "OpenClipStore",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(&cc.egui_ctx, data_dir())))),
    )
}
