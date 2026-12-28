#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod media;
#[cfg(test)]
mod private_clipboard;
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

/// A clipboard: a dark rounded board, a light sheet and a clip.
fn icon() -> egui::IconData {
    let inside = |x: i32, y: i32, [x0, y0, x1, y1]: [i32; 4], r: i32| {
        let dx = (x0 + r - x).max(x - (x1 - r)).max(0);
        let dy = (y0 + r - y).max(y - (y1 - r)).max(0);
        x >= x0 && x <= x1 && y >= y0 && y <= y1 && dx * dx + dy * dy <= r * r
    };
    let mut rgba = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64 {
        for x in 0..64 {
            rgba.extend(if inside(x, y, [22, 2, 41, 14], 4) {
                [245, 178, 62, 255]
            } else if inside(x, y, [16, 14, 47, 54], 2) {
                [246, 247, 250, 255]
            } else if inside(x, y, [9, 7, 54, 61], 7) {
                [47, 111, 208, 255]
            } else {
                [0; 4]
            });
        }
    }
    egui::IconData {
        rgba,
        width: 64,
        height: 64,
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 680.0])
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
