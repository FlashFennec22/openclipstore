//! The window: state, background work and drawing.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontFamily, FontId, Key, Layout, Rect, RichText,
    Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, ViewportCommand, WidgetInfo,
    pos2, text::LayoutJob, vec2,
};
use zeroize::Zeroizing;

use crate::clipboard::{self, Reply, Request};
use crate::media::{self, Preview};
use crate::richtext::{
    self, BOLD_FONT_FAMILY, COLOR_PALETTE, EditorState, RichTextDoc, TextSize, char_idx_to_byte,
};
use crate::store::{self, Content, Item, LoadError, Loaded, SaveJob, Vault};

pub const DEFAULT_WINDOW_SIZE: [f32; 2] = [540.0, 700.0];
const CARD_HEIGHT: f32 = 124.0;
/// How long the "Copied" badge stays, in seconds.
const BADGE_TIME: f64 = 1.5;
/// How long previews are kept after scrolling out of view, in seconds.
const PREVIEW_KEEP: f64 = 20.0;
const DANGER: Color32 = Color32::from_rgb(200, 50, 50);

type Password = Zeroizing<String>;

enum Msg {
    Clipboard(Reply),
    Saved(u64, Result<(), String>),
    Unlocked(Result<(Vec<Item>, Vault), String>),
    VaultReady(Result<Vault, String>),
    Preview(u64, Option<Preview>),
}

enum Screen {
    AlreadyRunning,
    LoadFailed {
        error: String,
        corrupt: bool,
    },
    Locked {
        sealed: Arc<Vec<u8>>,
        password: Password,
        error: String,
    },
    Open,
}

enum Dialog {
    ConfirmClear,
    Encryption,
    SetPassword {
        password: Password,
        repeat: Password,
        error: String,
    },
    SaveFailed,
}

enum Thumb {
    Loading,
    Failed,
    Ready {
        preview: Preview,
        texture: TextureHandle,
        shown: usize,
        seen: f64,
    },
}

pub struct App {
    ctx: egui::Context,
    dir: PathBuf,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    clip: Sender<Request>,
    saver: Sender<SaveJob>,

    screen: Screen,
    dialog: Option<Dialog>,
    items: Vec<Item>,
    vault: Option<Arc<Vault>>,
    thumbs: HashMap<u64, Thumb>,

    /// Counts changes; everything is on disk once `saved` catches up.
    revision: u64,
    saved: u64,
    save_error: Option<String>,
    /// Clipboard requests still being worked on.
    clip_pending: usize,
    deriving_key: bool,
    closing: bool,
    quit_anyway: bool,

    status: String,
    status_is_error: bool,
    copied: Option<(u64, f64)>,
    /// The item whose delete button was clicked once.
    confirm_delete: Option<u64>,
    /// Collapsible bottom rich text editor state.
    editor: EditorState,
    /// Held for as long as the app runs, so a second copy can't overwrite the store.
    _lock: Option<File>,
}

impl App {
    pub fn new(ctx: &egui::Context, dir: PathBuf) -> Self {
        richtext::install_fonts(ctx);
        ctx.all_styles_mut(|s| {
            s.spacing.button_padding = vec2(10.0, 5.0);
            s.spacing.item_spacing = vec2(8.0, 8.0);
        });

        let (tx, rx) = channel();
        let notify = |tx: &Sender<Msg>| {
            let (tx, ctx) = (tx.clone(), ctx.clone());
            move |msg| {
                let _ = tx.send(msg);
                ctx.request_repaint();
            }
        };
        let send = notify(&tx);
        let clip = clipboard::spawn_worker(dir.join("clip"), move |r| send(Msg::Clipboard(r)));
        let send = notify(&tx);
        let saver = store::spawn_saver(dir.clone(), move |rev, r| send(Msg::Saved(rev, r)));

        let mut app = Self {
            ctx: ctx.clone(),
            dir,
            tx,
            rx,
            clip,
            saver,
            screen: Screen::Open,
            dialog: None,
            items: vec![],
            vault: None,
            thumbs: HashMap::new(),
            revision: 0,
            saved: 0,
            save_error: None,
            clip_pending: 0,
            deriving_key: false,
            closing: false,
            quit_anyway: false,
            status: String::new(),
            status_is_error: false,
            copied: None,
            confirm_delete: None,
            editor: EditorState::default(),
            _lock: None,
        };
        app.start();
        app
    }

    fn start(&mut self) {
        let lock = fs::create_dir_all(&self.dir).and_then(|()| File::create(self.dir.join("lock")));
        let lock = lock
            .map_err(TryLockError::Error)
            .and_then(|f| f.try_lock().map(|()| f));
        match lock {
            Ok(file) => self._lock = Some(file),
            Err(TryLockError::WouldBlock) => return self.screen = Screen::AlreadyRunning,
            Err(TryLockError::Error(e)) => {
                let error = format!("Can't write to {}: {e}", self.dir.display());
                return self.screen = Screen::LoadFailed {
                    error,
                    corrupt: false,
                };
            }
        }
        // Files left from copying animations in the previous session.
        self.request(Request::Forget(None));
        self.load();
    }

    fn load(&mut self) {
        self.screen = match store::load(&self.dir) {
            Ok(Loaded::Items(items)) => {
                self.items = items;
                Screen::Open
            }
            Ok(Loaded::Locked(sealed)) => Screen::Locked {
                sealed: Arc::new(sealed),
                password: Password::default(),
                error: String::new(),
            },
            Err(LoadError::Io(error)) => Screen::LoadFailed {
                error,
                corrupt: false,
            },
            Err(LoadError::Corrupt) => Screen::LoadFailed {
                error: "The store file is damaged or was made by a newer version.".into(),
                corrupt: true,
            },
        };
    }

    // ---- Background work ----

    fn background(&self, work: impl FnOnce() -> Msg + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
    }

    fn request(&mut self, request: Request) {
        if self.clip.send(request).is_ok() {
            self.clip_pending += 1;
        }
    }

    /// Saves after every change, so a crash loses nothing and an encrypted
    /// store never exists on disk in readable form.
    fn save(&mut self) {
        self.revision += 1;
        let (items, vault) = (self.items.clone(), self.vault.clone());
        let _ = self.saver.send(SaveJob {
            revision: self.revision,
            items,
            vault,
        });
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Clipboard(reply) => {
                    self.clip_pending -= 1;
                    self.on_reply(reply);
                }
                Msg::Saved(revision, Ok(())) => {
                    self.saved = revision;
                    self.save_error = None;
                }
                Msg::Saved(_, Err(e)) => self.save_error = Some(e),
                Msg::Unlocked(Ok((items, vault))) => {
                    self.deriving_key = false;
                    self.items = items;
                    self.vault = Some(Arc::new(vault));
                    self.screen = Screen::Open;
                }
                Msg::Unlocked(Err(e)) => {
                    self.deriving_key = false;
                    if let Screen::Locked {
                        password, error, ..
                    } = &mut self.screen
                    {
                        *password = Password::default();
                        *error = e;
                    }
                }
                Msg::VaultReady(Ok(vault)) => {
                    self.deriving_key = false;
                    self.dialog = None;
                    self.vault = Some(Arc::new(vault));
                    self.save();
                    self.request(Request::Forget(None));
                    self.info("Encryption is on.");
                }
                Msg::VaultReady(Err(e)) => {
                    self.deriving_key = false;
                    if let Some(Dialog::SetPassword { error, .. }) = &mut self.dialog {
                        *error = e;
                    }
                }
                Msg::Preview(id, preview) => {
                    // Ignore it if the item was deleted in the meantime.
                    if self.thumbs.contains_key(&id) {
                        let thumb = preview.map_or(Thumb::Failed, |p| self.make_thumb(id, p));
                        self.thumbs.insert(id, thumb);
                    }
                }
            }
        }
    }

    fn on_reply(&mut self, reply: Reply) {
        match reply {
            Reply::Added { contents, skipped } => {
                let n = contents.len();
                contents.into_iter().for_each(|c| self.add(c));
                self.save();
                self.info(match (n, skipped) {
                    (1, 0) => "Added.".into(),
                    (n, 0) => format!("Added {n} items."),
                    (n, s) => format!("Added {n}; skipped {s} that aren't supported images."),
                });
            }
            Reply::Copied(id) => {
                self.copied = Some((id, self.now() + BADGE_TIME));
                self.info("Copied to the clipboard.");
            }
            Reply::Forgotten => {}
            Reply::Failed(e) => {
                self.status = e;
                self.status_is_error = true;
            }
        }
    }

    fn info(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.status_is_error = false;
    }

    fn now(&self) -> f64 {
        self.ctx.input(|i| i.time)
    }

    // ---- Changing the store ----

    /// Puts content at the top; pasting something again moves it there.
    fn add(&mut self, content: Content) {
        let created = unix_time();
        let item = match self.items.iter().position(|i| i.content == content) {
            Some(i) => Item {
                created,
                ..self.items.remove(i)
            },
            None => {
                let id = self.items.iter().map(|i| i.id).max().map_or(0, |id| id + 1);
                Item {
                    id,
                    created,
                    content,
                }
            }
        };
        self.items.insert(0, item);
    }

    fn delete(&mut self, id: u64) {
        self.items.retain(|i| i.id != id);
        self.thumbs.remove(&id);
        self.save();
        self.request(Request::Forget(Some(id)));
        self.info("Deleted.");
    }

    fn clear(&mut self) {
        self.items.clear();
        self.thumbs.clear();
        self.save();
        self.request(Request::Forget(None));
        self.info("Storage cleared.");
    }

    // ---- Input ----

    /// Whether Ctrl+V belongs to a password field rather than the list.
    fn typing_password(&self) -> bool {
        matches!(self.dialog, Some(Dialog::SetPassword { .. }))
            || matches!(self.screen, Screen::Locked { .. })
    }

    /// Whether Ctrl+V belongs to the bottom rich text editor.
    fn typing_editor(&self) -> bool {
        matches!(self.screen, Screen::Open)
            && self.dialog.is_none()
            && self.editor.open
            && self.editor.has_focus
    }

    /// Turns Ctrl+V into a text paste for password fields and the rich text editor.
    fn translate_input(&self, raw: &mut egui::RawInput) {
        if self.typing_password() {
            for event in &mut raw.events {
                if is_paste(event)
                    && let Some(text) = clipboard::read_text()
                {
                    *event = egui::Event::Paste(text.trim_end_matches(['\r', '\n']).into());
                }
            }
        } else if self.typing_editor() {
            for event in &mut raw.events {
                if is_paste(event)
                    && let Some(text) = clipboard::read_text()
                {
                    *event = egui::Event::Paste(text.replace("\r\n", "\n"));
                }
            }
        }
    }

    /// Everything that must also happen while the window is minimised.
    fn update(&mut self) {
        self.receive();

        if matches!(self.screen, Screen::Open) && self.dialog.is_none() {
            let paste_to_list = !self.typing_editor();
            let (pastes, files) = self.ctx.input(|i| {
                let pastes = if paste_to_list {
                    i.events.iter().filter(|e| is_paste(e)).count()
                } else {
                    0
                };
                let files = i.raw.dropped_files.iter().map(|f| f.path().to_owned());
                (pastes, files.collect::<Vec<_>>())
            });
            (0..pastes).for_each(|_| self.request(Request::Paste));
            if !files.is_empty() {
                self.request(Request::AddFiles(files));
            }
        }

        let idle = self.clip_pending == 0 && self.saved == self.revision && !self.deriving_key;
        if self.ctx.input(|i| i.viewport().close_requested()) && !idle && !self.quit_anyway {
            self.ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.closing = true;
            if self.save_error.is_some() {
                self.save(); // try once more before asking
                self.save_error = None;
            }
        } else if self.closing && idle {
            self.ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if self.closing && self.save_error.is_some() {
            self.closing = false;
            self.dialog = Some(Dialog::SaveFailed);
        }
    }

    // ---- Drawing ----

    fn draw(&mut self, ui: &mut Ui) {
        match self.screen {
            Screen::Open => self.draw_open(ui),
            Screen::Locked { .. } => self.draw_locked(ui),
            Screen::AlreadyRunning | Screen::LoadFailed { .. } => self.draw_problem(ui),
        }
        self.draw_dialog();
    }

    fn draw_problem(&mut self, ui: &mut Ui) {
        let mut retry = false;
        let mut set_aside = false;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.25);
                match &self.screen {
                    Screen::LoadFailed { error, corrupt } => {
                        ui.heading("Couldn't open your store");
                        ui.label(error);
                        ui.weak(store::store_path(&self.dir).display().to_string());
                        retry = ui.button("Try again").clicked();
                        if *corrupt {
                            set_aside = ui
                                .button("Start a new store")
                                .on_hover_text("The damaged file is renamed, not deleted.")
                                .clicked();
                        }
                    }
                    _ => {
                        ui.heading("OpenClipStore is already running");
                        ui.label("Switch to the other window, or close it and try again.");
                        retry = ui.button("Try again").clicked();
                    }
                }
            });
        });
        if set_aside {
            let to = self.dir.join(format!("store.damaged-{}.dat", unix_time()));
            if let Err(e) = fs::rename(store::store_path(&self.dir), to) {
                let error = format!("Couldn't rename the damaged file: {e}");
                self.screen = Screen::LoadFailed {
                    error,
                    corrupt: true,
                };
                return;
            }
        }
        if retry || set_aside {
            if self._lock.is_some() {
                self.load()
            } else {
                self.start()
            }
        }
    }

    fn draw_locked(&mut self, ui: &mut Ui) {
        let busy = self.deriving_key;
        let mut submit = false;
        egui::CentralPanel::default().show(ui, |ui| {
            let Screen::Locked {
                password, error, ..
            } = &mut self.screen
            else {
                return;
            };
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.25);
                ui.heading("Your store is encrypted");
                ui.label("Enter your password to unlock it.");
                ui.add_space(8.0);
                let field = egui::TextEdit::singleline(&mut **password)
                    .password(true)
                    .hint_text("Password")
                    .desired_width(240.0);
                let field = ui.add_enabled(!busy, field);
                submit = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if !busy && !submit && ui.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
                if busy {
                    ui.spinner();
                } else {
                    submit |= ui.button("Unlock").clicked();
                    if !error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, &*error);
                    }
                }
                ui.add_space(24.0);
                ui.weak("A forgotten password can't be recovered.");
            });
        });
        if submit
            && !busy
            && let Screen::Locked {
                sealed,
                password,
                error,
            } = &mut self.screen
            && !password.is_empty()
        {
            error.clear();
            let (sealed, password) = (sealed.clone(), password.clone());
            self.deriving_key = true;
            self.background(move || Msg::Unlocked(store::unlock(&sealed, &password)));
        }
    }

    fn draw_open(&mut self, ui: &mut Ui) {
        let margin = egui::Margin::symmetric(12, 8);
        let bar = egui::Frame::side_top_panel(ui.style()).inner_margin(margin);
        egui::Panel::top("toolbar").frame(bar).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Paste").on_hover_text("Ctrl+V").clicked() {
                    self.request(Request::Paste);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let clear = egui::Button::new("Clear all…");
                    if ui.add_enabled(!self.items.is_empty(), clear).clicked() {
                        self.dialog = Some(Dialog::ConfirmClear);
                    }
                    let on = self.vault.is_some();
                    let label = if on {
                        "Encryption: on"
                    } else {
                        "Encryption: off"
                    };
                    if ui.button(label).clicked() {
                        self.dialog = Some(if on {
                            Dialog::Encryption
                        } else {
                            set_password()
                        });
                    }
                });
            });
        });
        egui::Panel::bottom("status").frame(bar).show(ui, |ui| {
            ui.horizontal(|ui| {
                let bytes = self.items.iter().map(|i| i.content.len()).sum();
                let n = self.items.len();
                let plural = if n == 1 { "" } else { "s" };
                ui.weak(format!("{n} item{plural}, {}", human_size(bytes)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let red = ui.visuals().error_fg_color;
                    let text = if let Some(e) = &self.save_error {
                        RichText::new(format!("Not saved: {e}")).color(red)
                    } else if self.closing {
                        RichText::new("Saving…")
                    } else if self.status_is_error {
                        RichText::new(&self.status).color(red)
                    } else {
                        RichText::new(&self.status)
                    };
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
        self.draw_editor_drawer(ui, bar);
        egui::CentralPanel::default().show(ui, |ui| {
            if self.items.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.35);
                    ui.heading("Nothing here yet");
                    ui.label("Press Ctrl+V to store text or an image,\nor drop image files here.");
                });
            } else {
                self.draw_list(ui);
            }
            if ui.input(|i| !i.raw.hovered_files.is_empty()) {
                let stroke = Stroke::new(2.0, ui.visuals().selection.bg_fill);
                ui.painter()
                    .rect_stroke(ui.max_rect(), 8.0, stroke, StrokeKind::Inside);
            }
        });
    }

    fn draw_editor_drawer(&mut self, ui: &mut Ui, frame: egui::Frame) {
        let mut submit = false;
        let mut panel = egui::Panel::bottom("editor").frame(frame);
        if self.editor.open {
            panel = panel.default_size(260.0);
        }
        panel.show(ui, |ui| {
            // Header row: toggle button + actions when expanded.
            ui.horizontal(|ui| {
                let toggle_label = if self.editor.open {
                    "▾ Rich text editor"
                } else {
                    "▸ Rich text editor"
                };
                if ui
                    .add(egui::Button::new(toggle_label).frame(false))
                    .clicked()
                {
                    self.editor.open = !self.editor.open;
                    if self.editor.open {
                        self.editor.request_focus = true;
                    } else {
                        self.editor.has_focus = false;
                    }
                }
                if !self.editor.open {
                    if !self.editor.doc.is_empty() {
                        ui.weak("(draft)");
                    }
                    return;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let has_text = !self.editor.doc.is_empty();
                    let add_btn = egui::Button::new("Add to store");
                    if ui
                        .add_enabled(has_text, add_btn)
                        .on_hover_text("Ctrl+Enter")
                        .clicked()
                    {
                        submit = true;
                    }
                    if ui
                        .add_enabled(has_text, egui::Button::new("Clear"))
                        .clicked()
                    {
                        self.editor.clear();
                        self.editor.request_focus = true;
                    }
                });
            });

            if !self.editor.open {
                return;
            }

            ui.add_space(4.0);

            // Handle keyboard shortcuts while the editor has focus.
            if self.editor.has_focus && self.dialog.is_none() {
                let (b, i, u, enter) = ui.input_mut(|inp| {
                    let b = inp.consume_key(egui::Modifiers::COMMAND, Key::B);
                    let i = inp.consume_key(egui::Modifiers::COMMAND, Key::I);
                    let u = inp.consume_key(egui::Modifiers::COMMAND, Key::U);
                    let enter = inp.consume_key(egui::Modifiers::COMMAND, Key::Enter);
                    (b, i, u, enter)
                });
                if b {
                    self.editor.toggle_bold();
                }
                if i {
                    self.editor.toggle_italic();
                }
                if u {
                    self.editor.toggle_underline();
                }
                if enter && !self.editor.doc.is_empty() {
                    submit = true;
                }
            }

            // Formatting toolbar.
            let active = self.editor.active_style();
            let mut refocus = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().button_padding = vec2(6.0, 3.0);
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);

                let bold_text = RichText::new("B").family(FontFamily::Name(BOLD_FONT_FAMILY.into()));
                if ui
                    .add(egui::Button::new(bold_text).selected(active.bold))
                    .on_hover_text("Bold (Ctrl+B)")
                    .clicked()
                {
                    self.editor.toggle_bold();
                    refocus = true;
                }
                if ui
                    .add(egui::Button::new(RichText::new("I").italics()).selected(active.italic))
                    .on_hover_text("Italic (Ctrl+I)")
                    .clicked()
                {
                    self.editor.toggle_italic();
                    refocus = true;
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("U").underline())
                            .selected(active.underline),
                    )
                    .on_hover_text("Underline (Ctrl+U)")
                    .clicked()
                {
                    self.editor.toggle_underline();
                    refocus = true;
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("S").strikethrough())
                            .selected(active.strikethrough),
                    )
                    .on_hover_text("Strikethrough")
                    .clicked()
                {
                    self.editor.toggle_strikethrough();
                    refocus = true;
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("</>").monospace()).selected(active.code),
                    )
                    .on_hover_text("Code")
                    .clicked()
                {
                    self.editor.toggle_code();
                    refocus = true;
                }

                ui.separator();

                for (label, size) in [
                    ("Sm", TextSize::Small),
                    ("Norm", TextSize::Normal),
                    ("H", TextSize::Heading),
                ] {
                    if ui
                        .add(egui::Button::new(label).selected(active.size == size))
                        .on_hover_text(size.label())
                        .clicked()
                    {
                        self.editor.set_size(size);
                        refocus = true;
                    }
                }

                ui.separator();

                for &(name, color) in COLOR_PALETTE {
                    let selected = active.color == color;
                    let swatch_color = match color {
                        Some([r, g, b]) => Color32::from_rgb(r, g, b),
                        None => ui.visuals().strong_text_color(),
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                    let resp = resp.on_hover_text(name).on_hover_cursor(CursorIcon::PointingHand);
                    let center = rect.center();
                    ui.painter().circle_filled(center, 6.0, swatch_color);
                    if selected || resp.hovered() {
                        let stroke = if selected {
                            Stroke::new(2.0, ui.visuals().selection.bg_fill)
                        } else {
                            ui.visuals().widgets.hovered.bg_stroke
                        };
                        ui.painter().circle_stroke(center, 8.0, stroke);
                    }
                    if resp.clicked() {
                        self.editor.set_color(color);
                        refocus = true;
                    }
                }

                ui.separator();

                if ui
                    .button("Clear fmt")
                    .on_hover_text("Clear formatting")
                    .clicked()
                {
                    self.editor.clear_formatting();
                    refocus = true;
                }
            });

            if refocus {
                self.editor.request_focus = true;
            }

            ui.add_space(4.0);

            // Live WYSIWYG multiline text editor.
            let prev_snapshot = self.editor.doc.clone();
            let typing_style = self.editor.typing_style;
            let mut layouter =
                move |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
                    let s = buf.as_str();
                    let job = if s == prev_snapshot.text {
                        prev_snapshot.to_layout_job(ui.visuals(), 14.0, wrap_width, None, None)
                    } else {
                        let mut preview = prev_snapshot.clone();
                        preview.text = s.to_owned();
                        preview.reconcile_edit(&prev_snapshot.text, typing_style);
                        preview.to_layout_job(ui.visuals(), 14.0, wrap_width, None, None)
                    };
                    ui.fonts_mut(|f| f.layout_job(job))
                };

            let mut output_focus = false;
            let mut cursor_bytes = None;
            egui::ScrollArea::vertical()
                .id_salt("editor_scroll")
                .auto_shrink([false, true])
                .min_scrolled_height(104.0)
                .max_height(150.0)
                .show(ui, |ui| {
                    let edit = egui::TextEdit::multiline(&mut self.editor.doc.text)
                        .id_salt("rich_text_input")
                        .desired_width(f32::INFINITY)
                        .desired_rows(5)
                        .hint_text("Write formatted text…")
                        .layouter(&mut layouter);
                    let output = edit.show(ui);
                    if self.editor.request_focus {
                        output.response.request_focus();
                        self.editor.request_focus = false;
                    }
                    output_focus = output.response.has_focus();
                    if let Some(range) = output.cursor_range {
                        let [a, b] = range.sorted_cursors();
                        let start = char_idx_to_byte(&self.editor.doc.text, a.index.into());
                        let end = char_idx_to_byte(&self.editor.doc.text, b.index.into());
                        cursor_bytes = Some((start, end));
                    }
                });

            self.editor.sync_after_edit();
            self.editor.has_focus = output_focus;
            if output_focus {
                self.editor.update_cursor(cursor_bytes);
            }
        });

        if submit {
            self.submit_editor();
        }
    }

    fn submit_editor(&mut self) {
        if self.editor.doc.is_empty() {
            return;
        }
        let doc = std::mem::take(&mut self.editor.doc);
        let content = if doc.is_plain() {
            Content::Text(doc.text.into())
        } else {
            Content::RichText(Arc::new(doc))
        };
        self.add(content);
        self.save();
        self.editor.clear();
        self.info("Added.");
    }

    fn draw_list(&mut self, ui: &mut Ui) {
        let mut copy = None;
        let mut delete = None;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            CARD_HEIGHT,
            self.items.len(),
            |ui, rows| {
                for row in rows {
                    let item = self.items[row].clone();
                    ui.push_id(item.id, |ui| match self.draw_card(ui, &item) {
                        Some(CardAction::Copy) => copy = Some(item),
                        Some(CardAction::Delete) => delete = Some(item.id),
                        None => {}
                    });
                }
            },
        );
        if let Some(Item { id, content, .. }) = copy {
            self.confirm_delete = None;
            self.request(Request::Copy {
                id,
                content,
                private: self.vault.is_some(),
            });
        }
        if let Some(id) = delete {
            if self.confirm_delete.take() == Some(id) {
                self.delete(id);
            } else {
                self.confirm_delete = Some(id);
            }
        }
        let now = self.now();
        self.thumbs.retain(|_, t| match t {
            Thumb::Ready { seen, .. } => now - *seen < PREVIEW_KEEP,
            _ => true,
        });
    }

    fn draw_card(&mut self, ui: &mut Ui, item: &Item) -> Option<CardAction> {
        let size = vec2(ui.available_width(), CARD_HEIGHT);
        let (rect, card) = ui.allocate_exact_size(size, Sense::click());
        let card = card.on_hover_cursor(CursorIcon::PointingHand);
        let inner = rect.shrink2(vec2(12.0, 10.0));
        let footer = inner.bottom() - 18.0;
        let body = Rect::from_min_max(inner.min, pos2(inner.right(), footer - 6.0));

        let visuals = ui.visuals().clone();
        let (fill, border) = if card.hovered() || card.has_focus() {
            (
                visuals.widgets.hovered.weak_bg_fill,
                visuals.widgets.hovered.bg_stroke,
            )
        } else {
            (
                visuals.faint_bg_color,
                visuals.widgets.noninteractive.bg_stroke,
            )
        };
        ui.painter()
            .rect(rect, 8.0, fill, border, StrokeKind::Inside);

        let (kind, summary) = match &item.content {
            Content::Text(text) => {
                let summary: String = text.chars().take(80).collect();
                draw_text(ui, body, text);
                let chars = text.chars().count();
                (
                    format!(
                        "Text, {chars} character{}",
                        if chars == 1 { "" } else { "s" }
                    ),
                    summary,
                )
            }
            Content::RichText(doc) => {
                let summary: String = doc.text.chars().take(80).collect();
                draw_rich_text(ui, body, doc);
                let chars = doc.text.chars().count();
                (
                    format!(
                        "Rich text, {chars} character{}",
                        if chars == 1 { "" } else { "s" }
                    ),
                    summary,
                )
            }
            Content::Image(bytes) => {
                let mut kind = media::format_of(bytes)
                    .map_or("Image", media::format_name)
                    .into();
                if let Some((w, h)) = self.draw_image(ui, body, item.id, bytes) {
                    kind = format!("{kind}, {w} × {h}");
                }
                (kind.clone(), kind)
            }
        };
        card.widget_info(|| {
            WidgetInfo::labeled(egui::Role::Button, true, format!("Copy {summary}"))
        });

        let small = FontId::proportional(12.0);
        let details = format!("{kind}  ·  {}", age(item.created));
        let left = pos2(inner.left(), inner.bottom());
        ui.painter().text(
            left,
            Align2::LEFT_BOTTOM,
            details,
            small,
            visuals.weak_text_color(),
        );

        let asking = self.confirm_delete == Some(item.id);
        let label = RichText::new(if asking { "Really delete?" } else { "Delete" }).size(12.0);
        let color = if asking {
            DANGER
        } else {
            visuals.weak_text_color()
        };
        let width = if asking { 92.0 } else { 50.0 };
        let button = egui::Button::new(label.color(color)).frame(asking);
        let corner = Rect::from_min_max(
            pos2(inner.right() - width, footer),
            inner.max + vec2(0.0, 4.0),
        );
        let deleting = ui.put(corner, button).clicked();

        if let Some((id, until)) = self.copied
            && id == item.id
            && self.now() < until
        {
            let accent = visuals.selection.bg_fill;
            ui.painter()
                .rect_stroke(rect, 8.0, Stroke::new(2.0, accent), StrokeKind::Inside);
            let badge =
                Rect::from_min_size(pos2(inner.right() - 62.0, inner.top()), vec2(62.0, 22.0));
            ui.painter().rect_filled(badge, 6.0, accent);
            let (font, color) = (FontId::proportional(13.0), visuals.selection.stroke.color);
            ui.painter()
                .text(badge.center(), Align2::CENTER_CENTER, "Copied", font, color);
            let left = std::time::Duration::from_secs_f64(until - self.now());
            ui.request_repaint_after(left);
        }
        if deleting {
            Some(CardAction::Delete)
        } else {
            card.clicked().then_some(CardAction::Copy)
        }
    }

    /// Draws the preview, or starts loading it. Returns the original dimensions.
    fn draw_image(
        &mut self,
        ui: &Ui,
        body: Rect,
        id: u64,
        bytes: &Arc<[u8]>,
    ) -> Option<(u32, u32)> {
        let now = self.now();
        let message = match self.thumbs.get_mut(&id) {
            Some(Thumb::Ready {
                preview,
                texture,
                shown,
                seen,
            }) => {
                *seen = now;
                let (frame, wait) = preview.frame_at(now);
                if frame != *shown {
                    texture.set(preview.frames[frame].clone(), TextureOptions::LINEAR);
                    *shown = frame;
                }
                if let Some(wait) = wait {
                    ui.request_repaint_after(std::time::Duration::from_secs_f64(wait));
                }
                let full = vec2(preview.size.0 as f32, preview.size.1 as f32);
                let scale = (body.width() / full.x).min(body.height() / full.y).min(1.0);
                let rect = Rect::from_min_size(body.min, full * scale);
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
                return Some(preview.size);
            }
            Some(Thumb::Loading) => "Loading…",
            Some(Thumb::Failed) => "This image can't be shown.",
            None => {
                // Limit how many decode at once, e.g. while scrolling fast.
                let loading = self
                    .thumbs
                    .values()
                    .filter(|t| matches!(t, Thumb::Loading))
                    .count();
                if loading < 3 {
                    self.thumbs.insert(id, Thumb::Loading);
                    let bytes = bytes.clone();
                    self.background(move || {
                        let preview = std::panic::catch_unwind(|| media::preview(&bytes));
                        Msg::Preview(id, preview.ok().flatten())
                    });
                }
                "Loading…"
            }
        };
        let (font, color) = (FontId::proportional(14.0), ui.visuals().weak_text_color());
        ui.painter()
            .text(body.min, Align2::LEFT_TOP, message, font, color);
        None
    }

    fn make_thumb(&self, id: u64, preview: Preview) -> Thumb {
        let first = preview.frames[0].clone();
        let texture = self
            .ctx
            .load_texture(format!("item-{id}"), first, TextureOptions::LINEAR);
        Thumb::Ready {
            preview,
            texture,
            shown: 0,
            seen: self.now(),
        }
    }

    fn draw_dialog(&mut self) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let busy = self.deriving_key;
        let mut next = None;
        let modal = egui::Modal::new(egui::Id::unique("dialog")).show(&self.ctx.clone(), |ui| {
            ui.set_width(300.0);
            let mut keep = true;
            match &mut dialog {
                Dialog::ConfirmClear => {
                    let n = self.items.len();
                    ui.heading("Clear the storage?");
                    ui.label(if n == 1 {
                        "Are you sure? This permanently deletes the 1 stored item.".into()
                    } else {
                        format!("Are you sure? This permanently deletes all {n} stored items.")
                    });
                    ui.horizontal(|ui| {
                        if ui.add(danger("Delete everything")).clicked() {
                            self.clear();
                            keep = false;
                        }
                        keep &= !ui.button("Cancel").clicked();
                    });
                }
                Dialog::Encryption => {
                    ui.heading("Encryption is on");
                    ui.label("Your store asks for the password each time it starts.");
                    ui.horizontal(|ui| {
                        if ui.button("Change password").clicked() {
                            next = Some(set_password());
                        }
                        if ui.button("Turn off").clicked() {
                            self.vault = None;
                            self.save();
                            self.info("Encryption is off.");
                            keep = false;
                        }
                        keep &= !ui.button("Cancel").clicked();
                    });
                }
                Dialog::SetPassword {
                    password,
                    repeat,
                    error,
                } => {
                    ui.heading("Set a password");
                    ui.label(
                        "You'll need it each time the app starts. If you forget it, \
                         your stored items can't be recovered.",
                    );
                    let mut enter = false;
                    ui.add_enabled_ui(!busy, |ui| {
                        for (i, (value, hint)) in [
                            (&mut *password, "Password"),
                            (&mut *repeat, "Repeat password"),
                        ]
                        .into_iter()
                        .enumerate()
                        {
                            let field = egui::TextEdit::singleline(&mut **value)
                                .password(true)
                                .hint_text(hint)
                                .desired_width(f32::INFINITY);
                            let field = ui.add(field);
                            enter |= field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                            if i == 0 && ui.memory(|m| m.focused().is_none()) {
                                field.request_focus();
                            }
                        }
                    });
                    if !error.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, &*error);
                    }
                    ui.horizontal(|ui| {
                        if busy {
                            ui.spinner();
                            return;
                        }
                        if ui.button("Encrypt").clicked() || enter {
                            if password.is_empty() {
                                *error = "Enter a password.".into();
                            } else if password != repeat {
                                *error = "The passwords don't match.".into();
                            } else {
                                error.clear();
                                self.deriving_key = true;
                                let password = password.clone();
                                self.background(move || Msg::VaultReady(Vault::new(&password)));
                            }
                        }
                        keep &= !ui.button("Cancel").clicked();
                    });
                }
                Dialog::SaveFailed => {
                    ui.heading("Your changes aren't saved");
                    ui.label("If you quit now, your latest changes are lost.");
                    if let Some(e) = &self.save_error {
                        ui.weak(e);
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Try again").clicked() {
                            self.save_error = None;
                            self.save();
                            self.closing = true;
                            keep = false;
                        }
                        if ui.add(danger("Quit anyway")).clicked() {
                            self.quit_anyway = true;
                            self.ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                        keep &= !ui.button("Cancel").clicked();
                    });
                }
            }
            keep
        });
        // Escape or a click outside also cancels, except while the key is being made.
        if next.is_some() {
            self.dialog = next;
        } else if modal.inner && (busy || self.deriving_key || !modal.should_close()) {
            self.dialog = Some(dialog);
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.translate_input(raw);
    }

    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

enum CardAction {
    Copy,
    Delete,
}

fn set_password() -> Dialog {
    let (password, repeat) = (Password::default(), Password::default());
    Dialog::SetPassword {
        password,
        repeat,
        error: String::new(),
    }
}

fn danger(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(DANGER)
}

fn is_paste(event: &egui::Event) -> bool {
    matches!(event, egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. }
        if (*key == Key::V && modifiers.command_only())
            || (*key == Key::Insert && modifiers.shift_only())
            || *key == Key::Paste)
}

fn draw_text(ui: &Ui, body: Rect, text: &str) {
    // Only the start can be visible, so don't lay out megabytes of text.
    let start: String = text
        .trim_start()
        .chars()
        .take(800)
        .filter(|c| *c != '\r')
        .collect();
    let color = ui.visuals().strong_text_color();
    let mut job = LayoutJob::simple(start, FontId::proportional(14.0), color, body.width());
    job.wrap.max_rows = 4;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter()
        .with_clip_rect(body.intersect(ui.clip_rect()))
        .galley(body.min, galley, color);
}

fn draw_rich_text(ui: &Ui, body: Rect, doc: &RichTextDoc) {
    let job = doc.to_layout_job(ui.visuals(), 14.0, body.width(), Some(800), Some(4));
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter()
        .with_clip_rect(body.intersect(ui.clip_rect()))
        .galley(body.min, galley, ui.visuals().strong_text_color());
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn age(created: u64) -> String {
    let unit = |n: u64, name: &str| format!("{n} {name}{} ago", if n == 1 { "" } else { "s" });
    match unix_time().saturating_sub(created) {
        0..60 => "just now".into(),
        s @ 60..3600 => unit(s / 60, "minute"),
        s @ 3600..86400 => unit(s / 3600, "hour"),
        s => unit(s / 86400, "day"),
    }
}

fn human_size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1048576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1048576.0),
    }
}

/// Drives the real UI without a window, clicking widgets by their label.
#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput};
    use std::time::{Duration, Instant};

    struct Ui {
        app: App,
        ctx: egui::Context,
        /// Every piece of text drawn in the last frame, and where.
        texts: Vec<(String, Rect)>,
        closed: bool,
        time: f64,
    }

    impl Ui {
        fn new(dir: &std::path::Path) -> Self {
            let ctx = egui::Context::default();
            let app = App::new(&ctx, dir.into());
            let mut ui = Ui {
                app,
                ctx,
                texts: vec![],
                closed: false,
                time: 0.0,
            };
            ui.settle();
            ui
        }

        fn frame(&mut self, events: Vec<Event>, close: bool) {
            self.time += 0.05;
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    vec2(DEFAULT_WINDOW_SIZE[0], DEFAULT_WINDOW_SIZE[1]),
                )),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            if close {
                let viewport = raw.viewports.entry(egui::ViewportId::ROOT).or_default();
                viewport.events.push(egui::ViewportEvent::Close);
            }
            self.app.translate_input(&mut raw);
            let app = &mut self.app;
            let mut first = true;
            let mut out = self.ctx.run_ui(raw, |ui| {
                if std::mem::take(&mut first) {
                    app.update();
                }
                app.draw(ui);
            });
            let commands: Vec<_> = out
                .viewport_output
                .values()
                .flat_map(|v| v.commands.clone())
                .collect();
            self.closed |= commands.contains(&ViewportCommand::Close)
                || (close && !commands.contains(&ViewportCommand::CancelClose));
            out.textures_delta.clear(); // there is no GPU to upload to
            self.texts.clear();
            for shape in &out.shapes {
                collect_text(&shape.shape, &mut self.texts);
            }
        }

        fn settle(&mut self) {
            let start = Instant::now();
            loop {
                self.frame(vec![], false);
                let a = &self.app;
                let saving = a.saved != a.revision && a.save_error.is_none();
                let loading = a.thumbs.values().any(|t| matches!(t, Thumb::Loading));
                if a.clip_pending == 0 && !saving && !a.deriving_key && !loading {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "never settled");
                std::thread::sleep(Duration::from_millis(5));
            }
            (0..3).for_each(|_| self.frame(vec![], false));
        }

        fn sees(&self, text: &str) -> bool {
            self.texts.iter().any(|(t, _)| t.contains(text))
        }

        fn click(&mut self, text: &str) {
            let pos = self.texts.iter().rev().find(|(t, _)| t == text);
            let pos = pos
                .unwrap_or_else(|| panic!("no {text:?} in {:?}", self.texts))
                .1
                .center();
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![Event::PointerMoved(pos)], false);
            self.frame(vec![button(true)], false);
            self.frame(vec![button(false)], false);
            self.settle();
        }

        fn key(&mut self, key: Key) {
            let event = |pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![event(true), event(false)], false);
            self.frame(vec![], false);
        }

        fn write(&mut self, text: &str) {
            self.frame(vec![Event::Text(text.into())], false);
        }

        fn add(&mut self, content: Content) {
            self.app.on_reply(Reply::Added {
                contents: vec![content],
                skipped: 0,
            });
            self.settle();
        }

        fn close(mut self) {
            self.frame(vec![], true);
            let start = Instant::now();
            while !self.closed {
                assert!(start.elapsed() < Duration::from_secs(20), "never closed");
                std::thread::sleep(Duration::from_millis(5));
                self.frame(vec![], false);
            }
        }
    }

    fn collect_text(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_text(s, out)),
            egui::Shape::Text(t) => {
                out.push((
                    t.galley.text().into(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                ));
            }
            _ => {}
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ocs-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
        fn raw(&self) -> Vec<u8> {
            fs::read(store::store_path(&self.0)).unwrap()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn contains(bytes: &[u8], text: &str) -> bool {
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    }

    #[test]
    fn items_persist_and_repeats_move_to_the_top() {
        let dir = TempDir::new("persist");
        let mut ui = Ui::new(&dir.0);
        assert!(ui.sees("Nothing here yet"));
        ui.add(Content::Text("first note".into()));
        ui.add(Content::Image(media::tests::gif(3).into()));
        ui.add(Content::Text("first note".into()));
        assert!(ui.sees("GIF, 1000 × 500") && ui.sees("2 items"));
        ui.close();

        let mut ui = Ui::new(&dir.0);
        assert_eq!(ui.app.items[0].content, Content::Text("first note".into()));
        assert!(ui.sees("first note") && ui.sees("GIF, 1000 × 500"));
        ui.click("Delete"); // the last one drawn: the GIF
        assert_eq!(ui.app.items.len(), 2, "deleting takes a second click");
        ui.click("Really delete?");
        assert_eq!(ui.app.items.len(), 1);
        ui.close();
    }

    #[test]
    fn clearing_asks_first() {
        let dir = TempDir::new("clear");
        let mut ui = Ui::new(&dir.0);
        ui.add(Content::Text("keep-me".into()));
        ui.click("Clear all…");
        assert!(ui.sees("Are you sure?"));
        ui.click("Cancel");
        assert!(!ui.sees("Are you sure?") && ui.sees("keep-me"));
        ui.click("Clear all…");
        ui.key(Key::Escape);
        assert!(!ui.sees("Are you sure?") && ui.app.items.len() == 1);
        ui.click("Clear all…");
        ui.click("Delete everything");
        assert!(ui.sees("Nothing here yet"));
        assert!(!contains(&dir.raw(), "keep-me"));
        ui.close();
    }

    #[test]
    fn encryption_from_setup_to_turning_it_off() {
        let dir = TempDir::new("encrypt");
        let mut ui = Ui::new(&dir.0);
        ui.add(Content::Text("top-secret".into()));
        assert!(contains(&dir.raw(), "top-secret"));

        ui.click("Encryption: off");
        ui.write("hunter2");
        ui.click("Encrypt");
        assert!(ui.sees("don't match"));
        ui.click("Repeat password");
        ui.write("hunter2");
        ui.click("Encrypt");
        assert!(ui.sees("Encryption: on"));
        assert!(!contains(&dir.raw(), "top-secret"));
        ui.add(Content::Text("also-secret".into()));
        assert!(!contains(&dir.raw(), "also-secret"));
        ui.close();

        let mut ui = Ui::new(&dir.0);
        assert!(ui.sees("Your store is encrypted") && !ui.sees("top-secret"));
        ui.write("wrong");
        ui.key(Key::Enter);
        ui.settle();
        assert!(ui.sees("Wrong password") && ui.app.items.is_empty());
        ui.write("hunter2");
        ui.key(Key::Enter);
        ui.settle();
        assert!(ui.sees("top-secret") && ui.sees("also-secret"));
        ui.click("Encryption: on");
        ui.click("Turn off");
        assert!(contains(&dir.raw(), "top-secret"));
        ui.close();
    }

    #[test]
    fn closing_right_after_a_change_still_saves_it() {
        let dir = TempDir::new("close");
        let mut ui = Ui::new(&dir.0);
        let contents = vec![Content::Text("last-second".into())];
        ui.app.on_reply(Reply::Added {
            contents,
            skipped: 0,
        });
        ui.close();
        assert!(contains(&dir.raw(), "last-second"));
    }

    #[test]
    fn a_failed_save_blocks_closing_until_confirmed() {
        let dir = TempDir::new("savefail");
        let mut ui = Ui::new(&dir.0);
        // A folder in the way makes every save fail.
        fs::create_dir_all(dir.0.join("store.tmp")).unwrap();
        ui.add(Content::Text("unsaved".into()));
        assert!(ui.sees("Not saved"));
        ui.frame(vec![], true);
        ui.settle();
        assert!(!ui.closed && ui.sees("Your changes aren't saved"));
        fs::remove_dir(dir.0.join("store.tmp")).unwrap();
        ui.click("Try again");
        assert!(ui.closed && contains(&dir.raw(), "unsaved"));
    }

    #[test]
    fn damaged_files_are_set_aside_and_second_instances_refused() {
        let dir = TempDir::new("damaged");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(store::store_path(&dir.0), b"garbage").unwrap();
        let mut ui = Ui::new(&dir.0);
        assert!(ui.sees("Couldn't open your store"));
        assert_eq!(dir.raw(), b"garbage");
        ui.click("Start a new store");
        assert!(ui.sees("Nothing here yet"));
        let kept = fs::read_dir(&dir.0).unwrap().flatten();
        assert!(
            kept.into_iter()
                .any(|f| f.file_name().to_string_lossy().contains("damaged"))
        );

        let second = Ui::new(&dir.0);
        assert!(second.sees("already running"));
    }

    #[test]
    fn ctrl_v_stores_and_clicking_copies() {
        let _guard = crate::private_clipboard::enter();
        let dir = TempDir::new("e2e");
        let ctrl_v = |pressed| Event::Key {
            key: Key::V,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers {
                ctrl: true,
                command: true,
                ..Modifiers::NONE
            },
        };
        let mut ui = Ui::new(&dir.0);
        for text in ["older entry", "newer entry"] {
            clipboard_win::set_clipboard_string(text).unwrap();
            ui.frame(vec![ctrl_v(true), ctrl_v(false)], false);
            ui.settle();
        }
        assert_eq!(ui.app.items.len(), 2);
        ui.click("older entry");
        assert!(ui.sees("Copied"));
        assert_eq!(clipboard::read_text().as_deref(), Some("older entry"));

        // In a password field, Ctrl+V fills in the field instead.
        ui.click("Encryption: off");
        ui.frame(vec![ctrl_v(true), ctrl_v(false)], false);
        ui.settle();
        assert_eq!(ui.app.items.len(), 2);
        let Some(Dialog::SetPassword { password, .. }) = &ui.app.dialog else {
            panic!()
        };
        assert_eq!(password.as_str(), "older entry");
        ui.close();
    }

    #[test]
    fn rich_text_editor_collapses_formats_and_persists() {
        let dir = TempDir::new("richtext");
        let mut ui = Ui::new(&dir.0);

        // Collapsed by default.
        assert!(!ui.app.editor.open);
        assert!(ui.sees("▸ Rich text editor"));
        assert!(!ui.sees("Add to store"));

        // Expand the drawer.
        ui.click("▸ Rich text editor");
        assert!(ui.app.editor.open);
        assert!(ui.sees("▾ Rich text editor"));
        assert!(ui.sees("Add to store"));

        // Toggle Bold, type text, then toggle Bold off and type more.
        ui.click("B");
        ui.write("Hello");
        ui.settle();
        ui.click("B");
        ui.write(" world");
        ui.settle();

        assert_eq!(ui.app.editor.doc.text, "Hello world");
        assert!(ui.app.editor.doc.style_at(0).bold);
        assert!(!ui.app.editor.doc.style_at(6).bold);

        // Collapsing preserves the draft.
        ui.click("▾ Rich text editor");
        assert!(!ui.app.editor.open);
        assert!(ui.sees("(draft)"));
        ui.click("▸ Rich text editor");
        assert_eq!(ui.app.editor.doc.text, "Hello world");

        // Add to store creates a RichText item and clears the editor.
        ui.click("Add to store");
        assert!(ui.app.editor.doc.is_empty());
        assert_eq!(ui.app.items.len(), 1);
        assert!(ui.sees("Rich text, 11 characters"));
        let Content::RichText(doc) = &ui.app.items[0].content else {
            panic!("expected rich text item");
        };
        assert_eq!(doc.text, "Hello world");
        assert!(doc.style_at(0).bold);
        assert!(!doc.style_at(6).bold);
        ui.close();

        // Reloading from disk preserves the rich text item and starts collapsed.
        let ui = Ui::new(&dir.0);
        assert!(!ui.app.editor.open);
        assert_eq!(ui.app.items.len(), 1);
        assert!(ui.sees("Hello world"));
        assert!(ui.sees("Rich text, 11 characters"));
        ui.close();
    }

    #[test]
    fn editor_drawer_fits_toolbar_on_one_row_and_does_not_clip_input() {
        let dir = TempDir::new("editor_layout");
        let mut ui = Ui::new(&dir.0);
        ui.click("▸ Rich text editor");

        let rect_of = |ui: &Ui, label: &str| {
            ui.texts
                .iter()
                .rev()
                .find(|(t, _)| t == label)
                .unwrap_or_else(|| panic!("missing {label:?}"))
                .1
        };

        // Every formatting control should sit on a single row at the default window width.
        let bold = rect_of(&ui, "B");
        let clear_fmt = rect_of(&ui, "Clear fmt");
        assert!(
            (bold.center().y - clear_fmt.center().y).abs() < 4.0,
            "toolbar wrapped: B at y={:.1}, Clear fmt at y={:.1}",
            bold.center().y,
            clear_fmt.center().y,
        );

        // The 5-row text box (~84px) + panel margins (~16px) should fit comfortably above the
        // status bar without being clipped to egui's 64px default ScrollArea min height.
        let hint = rect_of(&ui, "Write formatted text…");
        let status = rect_of(&ui, "0 items, 0 B");
        let space_below_hint = status.min.y - hint.min.y;
        assert!(
            space_below_hint >= 95.0,
            "editor input looks vertically cramped: only {space_below_hint:.1}px between hint and status bar",
        );

        // Typing multiple lines should let the editor grow comfortably within max_height.
        ui.write("line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7");
        ui.settle();
        let text = rect_of(&ui, "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7");
        let status = rect_of(&ui, "0 items, 0 B");
        let grown_space = status.min.y - text.min.y;
        assert!(
            grown_space > space_below_hint,
            "editor should expand as lines are added (before={space_below_hint:.1}, after={grown_space:.1})",
        );

        ui.close();
    }
}
