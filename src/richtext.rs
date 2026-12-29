//! Rich text document model, live WYSIWYG editor state, HTML export, and egui layout.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextFormat, Visuals,
    text::LayoutJob,
};

pub const BOLD_FONT_FAMILY: &str = "bold";

/// Palette of text colors offered in the editor toolbar.
pub const COLOR_PALETTE: &[(&str, Option<[u8; 3]>)] = &[
    ("Default", None),
    ("Red", Some([210, 55, 55])),
    ("Orange", Some([215, 120, 30])),
    ("Green", Some([45, 155, 75])),
    ("Blue", Some([45, 125, 220])),
    ("Purple", Some([145, 75, 210])),
];

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum TextSize {
    Small,
    #[default]
    Normal,
    Heading,
}

impl TextSize {
    pub fn label(self) -> &'static str {
        match self {
            TextSize::Small => "Small",
            TextSize::Normal => "Normal",
            TextSize::Heading => "Heading",
        }
    }

    fn scale(self) -> f32 {
        match self {
            TextSize::Small => 0.85,
            TextSize::Normal => 1.0,
            TextSize::Heading => 1.35,
        }
    }

    fn to_byte(self) -> u8 {
        match self {
            TextSize::Normal => 0,
            TextSize::Small => 1,
            TextSize::Heading => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(TextSize::Normal),
            1 => Some(TextSize::Small),
            2 => Some(TextSize::Heading),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct TextStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub size: TextSize,
    pub color: Option<[u8; 3]>,
}

impl TextStyle {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StyleRun {
    /// Byte offset start (inclusive, UTF-8 char boundary).
    pub start: usize,
    /// Byte offset end (exclusive, UTF-8 char boundary).
    pub end: usize,
    pub style: TextStyle,
}

/// A rich text document: plain UTF-8 text plus sorted, non-overlapping style runs.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct RichTextDoc {
    pub text: String,
    pub runs: Vec<StyleRun>,
}

impl RichTextDoc {
    #[cfg(test)]
    pub fn new(text: impl Into<String>, runs: Vec<StyleRun>) -> Self {
        let mut doc = Self {
            text: text.into(),
            runs,
        };
        doc.normalize();
        doc
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn is_plain(&self) -> bool {
        self.runs.is_empty()
    }

    /// Approximate byte size for status bar display.
    pub fn approx_bytes(&self) -> usize {
        self.text.len() + self.runs.len() * 20
    }

    /// Ensures runs are clamped, sorted, non-overlapping, non-empty, non-default, and merged.
    pub fn normalize(&mut self) {
        let len = self.text.len();
        self.runs.retain_mut(|r| {
            r.start = r.start.min(len);
            r.end = r.end.min(len);
            r.start < r.end
                && !r.style.is_default()
                && self.text.is_char_boundary(r.start)
                && self.text.is_char_boundary(r.end)
        });
        self.runs.sort_by_key(|r| (r.start, r.end));

        let mut merged: Vec<StyleRun> = Vec::with_capacity(self.runs.len());
        for run in self.runs.drain(..) {
            if let Some(last) = merged.last_mut() {
                if run.start < last.end {
                    // Resolve overlap in favour of the later run.
                    let clamped_start = last.end;
                    if clamped_start >= run.end {
                        continue;
                    }
                    if last.style == run.style {
                        last.end = run.end;
                    } else {
                        merged.push(StyleRun {
                            start: clamped_start,
                            end: run.end,
                            style: run.style,
                        });
                    }
                    continue;
                }
                if last.end == run.start && last.style == run.style {
                    last.end = run.end;
                    continue;
                }
            }
            merged.push(run);
        }
        self.runs = merged;
    }

    /// Returns the style at byte offset `pos`.
    pub fn style_at(&self, pos: usize) -> TextStyle {
        self.runs
            .iter()
            .find(|r| r.start <= pos && pos < r.end)
            .map_or_else(TextStyle::default, |r| r.style)
    }

    /// Returns true if every byte in `start..end` satisfies `pred`.
    pub fn range_all(&self, start: usize, end: usize, pred: impl Fn(&TextStyle) -> bool) -> bool {
        if start >= end || end > self.text.len() {
            return false;
        }
        let mut cursor = start;
        for run in &self.runs {
            if run.end <= cursor {
                continue;
            }
            if run.start >= end {
                break;
            }
            if run.start > cursor && !pred(&TextStyle::default()) {
                return false;
            }
            if !pred(&run.style) {
                return false;
            }
            cursor = run.end.min(end);
        }
        if cursor < end && !pred(&TextStyle::default()) {
            return false;
        }
        true
    }

    /// Modifies the style over byte range `start..end` using `mutate`.
    pub fn modify_range(
        &mut self,
        start: usize,
        end: usize,
        mutate: impl Fn(&mut TextStyle),
    ) {
        if start >= end || end > self.text.len() {
            return;
        }
        if !self.text.is_char_boundary(start) || !self.text.is_char_boundary(end) {
            return;
        }

        let mut next: Vec<StyleRun> = Vec::with_capacity(self.runs.len() + 3);
        let mut cursor = start;

        for run in self.runs.drain(..) {
            if run.end <= start || run.start >= end {
                next.push(run);
                continue;
            }
            // Untouched prefix before `start`.
            if run.start < start {
                next.push(StyleRun {
                    start: run.start,
                    end: start,
                    style: run.style,
                });
            }
            // Default-styled gap before this run inside `start..end`.
            let overlap_start = run.start.max(start);
            if overlap_start > cursor {
                let mut style = TextStyle::default();
                mutate(&mut style);
                if !style.is_default() {
                    next.push(StyleRun {
                        start: cursor,
                        end: overlap_start,
                        style,
                    });
                }
            }
            // Overlapping part of this run.
            let overlap_end = run.end.min(end);
            let mut style = run.style;
            mutate(&mut style);
            if !style.is_default() {
                next.push(StyleRun {
                    start: overlap_start,
                    end: overlap_end,
                    style,
                });
            }
            cursor = overlap_end;
            // Untouched suffix after `end`.
            if run.end > end {
                next.push(StyleRun {
                    start: end,
                    end: run.end,
                    style: run.style,
                });
            }
        }

        // Trailing default-styled gap inside `start..end`.
        if cursor < end {
            let mut style = TextStyle::default();
            mutate(&mut style);
            if !style.is_default() {
                next.push(StyleRun {
                    start: cursor,
                    end: end,
                    style,
                });
            }
        }

        self.runs = next;
        self.normalize();
    }

    /// Updates runs after `self.text` changed from `old_text` to `self.text`.
    /// Newly inserted bytes receive `insert_style`.
    pub fn reconcile_edit(&mut self, old_text: &str, insert_style: TextStyle) {
        if old_text == self.text {
            return;
        }
        let old_bytes = old_text.as_bytes();
        let new_bytes = self.text.as_bytes();

        // Common prefix aligned to UTF-8 char boundary.
        let mut prefix = old_bytes
            .iter()
            .zip(new_bytes.iter())
            .take_while(|(a, b)| a == b)
            .count();
        while prefix > 0 && (!old_text.is_char_boundary(prefix) || !self.text.is_char_boundary(prefix))
        {
            prefix -= 1;
        }

        // Common suffix aligned to UTF-8 char boundary without overlapping prefix.
        let max_suffix = (old_bytes.len() - prefix).min(new_bytes.len() - prefix);
        let mut suffix = old_bytes
            .iter()
            .rev()
            .zip(new_bytes.iter().rev())
            .take(max_suffix)
            .take_while(|(a, b)| a == b)
            .count();
        while suffix > 0
            && (!old_text.is_char_boundary(old_bytes.len() - suffix)
                || !self.text.is_char_boundary(new_bytes.len() - suffix))
        {
            suffix -= 1;
        }

        let old_start = prefix;
        let old_end = old_bytes.len() - suffix;
        let new_start = prefix;
        let new_end = new_bytes.len() - suffix;
        let delta = new_end as isize - old_end as isize;

        let mut next: Vec<StyleRun> = Vec::with_capacity(self.runs.len() + 2);
        for run in self.runs.drain(..) {
            if run.end <= old_start {
                next.push(run);
            } else if run.start >= old_end {
                next.push(StyleRun {
                    start: (run.start as isize + delta) as usize,
                    end: (run.end as isize + delta) as usize,
                    style: run.style,
                });
            } else {
                if run.start < old_start {
                    next.push(StyleRun {
                        start: run.start,
                        end: old_start,
                        style: run.style,
                    });
                }
                if run.end > old_end {
                    next.push(StyleRun {
                        start: (old_end as isize + delta) as usize,
                        end: (run.end as isize + delta) as usize,
                        style: run.style,
                    });
                }
            }
        }

        if new_end > new_start && !insert_style.is_default() {
            next.push(StyleRun {
                start: new_start,
                end: new_end,
                style: insert_style,
            });
        }

        self.runs = next;
        self.normalize();
    }

    /// Builds an egui `LayoutJob` for rendering either the full editor or a clipped card preview.
    pub fn to_layout_job(
        &self,
        visuals: &Visuals,
        base_size: f32,
        wrap_width: f32,
        max_chars: Option<usize>,
        max_rows: Option<usize>,
    ) -> LayoutJob {
        let mut job = LayoutJob::default();
        job.wrap.max_width = wrap_width;
        if let Some(rows) = max_rows {
            job.wrap.max_rows = rows;
        }

        let limit = match max_chars {
            Some(n) => self
                .text
                .char_indices()
                .nth(n)
                .map_or(self.text.len(), |(idx, _)| idx),
            None => self.text.len(),
        };

        let mut cursor = 0;
        for run in &self.runs {
            if run.start >= limit {
                break;
            }
            if run.start > cursor {
                let slice = &self.text[cursor..run.start.min(limit)];
                job.append(
                    slice,
                    0.0,
                    text_format_for(&TextStyle::default(), visuals, base_size),
                );
            }
            let end = run.end.min(limit);
            if end > run.start {
                job.append(
                    &self.text[run.start..end],
                    0.0,
                    text_format_for(&run.style, visuals, base_size),
                );
                cursor = end;
            }
        }
        if cursor < limit {
            job.append(
                &self.text[cursor..limit],
                0.0,
                text_format_for(&TextStyle::default(), visuals, base_size),
            );
        }
        job
    }

    /// Renders the document as an HTML fragment suitable for pasting into rich text apps.
    pub fn to_html_fragment(&self) -> String {
        let mut out = String::with_capacity(self.text.len() + 64);
        let mut cursor = 0;
        for run in &self.runs {
            if run.start > cursor {
                push_html_escaped(&mut out, &self.text[cursor..run.start]);
            }
            push_styled_html(&mut out, &self.text[run.start..run.end], &run.style);
            cursor = run.end;
        }
        if cursor < self.text.len() {
            push_html_escaped(&mut out, &self.text[cursor..]);
        }
        out
    }

    /// Formats the document in the Windows `HTML Format` (CF_HTML) clipboard envelope.
    pub fn to_cf_html(&self) -> String {
        let fragment = self.to_html_fragment();
        let prefix = "<html><body>\r\n<!--StartFragment-->";
        let suffix = "<!--EndFragment-->\r\n</body></html>";
        // Header length is fixed because each offset is formatted as 10 digits.
        let header_len = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
        let start_html = header_len;
        let start_fragment = start_html + prefix.len();
        let end_fragment = start_fragment + fragment.len();
        let end_html = end_fragment + suffix.len();
        format!(
            "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{prefix}{fragment}{suffix}"
        )
    }

    /// Encodes the document into a compact binary representation for `store.dat`.
    pub fn encode_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + 8 + self.text.len() + 8 + self.runs.len() * 21);
        out.push(1u8); // format version
        out.extend((self.text.len() as u64).to_le_bytes());
        out.extend(self.text.as_bytes());
        out.extend((self.runs.len() as u64).to_le_bytes());
        for run in &self.runs {
            out.extend((run.start as u64).to_le_bytes());
            out.extend((run.end as u64).to_le_bytes());
            let mut flags = 0u8;
            if run.style.bold {
                flags |= 1 << 0;
            }
            if run.style.italic {
                flags |= 1 << 1;
            }
            if run.style.underline {
                flags |= 1 << 2;
            }
            if run.style.strikethrough {
                flags |= 1 << 3;
            }
            if run.style.code {
                flags |= 1 << 4;
            }
            if run.style.color.is_some() {
                flags |= 1 << 5;
            }
            out.push(flags);
            out.push(run.style.size.to_byte());
            if let Some(rgb) = run.style.color {
                out.extend(rgb);
            }
        }
        out
    }

    /// Decodes a document encoded by [`encode_bytes`].
    pub fn decode_bytes(mut data: &[u8]) -> Option<Self> {
        fn take<'a>(buf: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            let (head, tail) = buf.split_at_checked(n)?;
            *buf = tail;
            Some(head)
        }
        fn take_u64(buf: &mut &[u8]) -> Option<u64> {
            let arr: [u8; 8] = take(buf, 8)?.try_into().ok()?;
            Some(u64::from_le_bytes(arr))
        }

        let [version] = take(&mut data, 1)? else {
            return None;
        };
        if *version != 1 {
            return None;
        }
        let text_len = usize::try_from(take_u64(&mut data)?).ok()?;
        let text_bytes = take(&mut data, text_len)?;
        let text = std::str::from_utf8(text_bytes).ok()?.to_owned();

        let run_count = usize::try_from(take_u64(&mut data)?).ok()?;
        let mut runs = Vec::with_capacity(run_count.min(1024));
        for _ in 0..run_count {
            let start = usize::try_from(take_u64(&mut data)?).ok()?;
            let end = usize::try_from(take_u64(&mut data)?).ok()?;
            let [flags, size_byte] = take(&mut data, 2)? else {
                return None;
            };
            let size = TextSize::from_byte(*size_byte)?;
            let color = if flags & (1 << 5) != 0 {
                let rgb: [u8; 3] = take(&mut data, 3)?.try_into().ok()?;
                Some(rgb)
            } else {
                None
            };
            if start >= end
                || end > text.len()
                || !text.is_char_boundary(start)
                || !text.is_char_boundary(end)
            {
                return None;
            }
            runs.push(StyleRun {
                start,
                end,
                style: TextStyle {
                    bold: flags & (1 << 0) != 0,
                    italic: flags & (1 << 1) != 0,
                    underline: flags & (1 << 2) != 0,
                    strikethrough: flags & (1 << 3) != 0,
                    code: flags & (1 << 4) != 0,
                    size,
                    color,
                },
            });
        }
        if !data.is_empty() {
            return None;
        }
        let mut doc = Self { text, runs };
        doc.normalize();
        Some(doc)
    }
}

/// Interactive state for the collapsible bottom rich text editor.
#[derive(Default)]
pub struct EditorState {
    pub open: bool,
    pub doc: RichTextDoc,
    prev_text: String,
    pub typing_style: TextStyle,
    /// Last known selection (start_byte, end_byte) in `doc.text`.
    pub selection: Option<(usize, usize)>,
    last_cursor: Option<usize>,
    pub has_focus: bool,
    pub request_focus: bool,
}

impl EditorState {
    pub fn clear(&mut self) {
        self.doc = RichTextDoc::default();
        self.prev_text.clear();
        self.typing_style = TextStyle::default();
        self.selection = None;
        self.last_cursor = None;
    }

    pub fn sync_after_edit(&mut self) {
        if self.doc.text != self.prev_text {
            self.doc.reconcile_edit(&self.prev_text, self.typing_style);
            self.prev_text = self.doc.text.clone();
        }
    }

    pub fn update_cursor(&mut self, cursor_range: Option<(usize, usize)>) {
        self.selection = cursor_range;
        if let Some((start, end)) = cursor_range
            && start == end
            && self.last_cursor != Some(start)
        {
            self.last_cursor = Some(start);
            // Sample the character just before the caret (or at 0 if at start).
            let probe = if start > 0 {
                prev_char_boundary(&self.doc.text, start)
            } else {
                0
            };
            if !self.doc.text.is_empty() && probe < self.doc.text.len() {
                self.typing_style = self.doc.style_at(probe);
            }
        }
    }

    /// Returns the style to highlight as active on the toolbar.
    pub fn active_style(&self) -> TextStyle {
        if let Some((start, end)) = self.selection
            && start < end
            && end <= self.doc.text.len()
        {
            return TextStyle {
                bold: self.doc.range_all(start, end, |s| s.bold),
                italic: self.doc.range_all(start, end, |s| s.italic),
                underline: self.doc.range_all(start, end, |s| s.underline),
                strikethrough: self.doc.range_all(start, end, |s| s.strikethrough),
                code: self.doc.range_all(start, end, |s| s.code),
                size: self.doc.style_at(start).size,
                color: self.doc.style_at(start).color,
            };
        }
        self.typing_style
    }

    pub fn toggle_bold(&mut self) {
        self.toggle_flag(|s| s.bold, |s, v| s.bold = v);
    }

    pub fn toggle_italic(&mut self) {
        self.toggle_flag(|s| s.italic, |s, v| s.italic = v);
    }

    pub fn toggle_underline(&mut self) {
        self.toggle_flag(|s| s.underline, |s, v| s.underline = v);
    }

    pub fn toggle_strikethrough(&mut self) {
        self.toggle_flag(|s| s.strikethrough, |s, v| s.strikethrough = v);
    }

    pub fn toggle_code(&mut self) {
        self.toggle_flag(|s| s.code, |s, v| s.code = v);
    }

    pub fn set_size(&mut self, size: TextSize) {
        if let Some((start, end)) = self.selection
            && start < end
        {
            self.doc.modify_range(start, end, |s| s.size = size);
        }
        self.typing_style.size = size;
    }

    pub fn set_color(&mut self, color: Option<[u8; 3]>) {
        if let Some((start, end)) = self.selection
            && start < end
        {
            self.doc.modify_range(start, end, |s| s.color = color);
        }
        self.typing_style.color = color;
    }

    pub fn clear_formatting(&mut self) {
        if let Some((start, end)) = self.selection
            && start < end
        {
            self.doc.modify_range(start, end, |s| *s = TextStyle::default());
        }
        self.typing_style = TextStyle::default();
    }

    fn toggle_flag(&mut self, get: impl Fn(&TextStyle) -> bool, set: impl Fn(&mut TextStyle, bool)) {
        if let Some((start, end)) = self.selection
            && start < end
        {
            let target = !self.doc.range_all(start, end, &get);
            self.doc.modify_range(start, end, |s| set(s, target));
            set(&mut self.typing_style, target);
        } else {
            let target = !get(&self.typing_style);
            set(&mut self.typing_style, target);
        }
    }
}

/// Converts a character index (as used by `egui::text::CCursor`) into a UTF-8 byte offset.
pub fn char_idx_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

fn prev_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 {
        idx -= 1;
        if text.is_char_boundary(idx) {
            return idx;
        }
    }
    0
}

/// Registers a `"bold"` font family from Windows system fonts so bold text renders visibly bold.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let bold_candidates = [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\calibrib.ttf",
    ];
    let mut bold_chain = Vec::new();
    for path in bold_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("system_bold".to_owned(), Arc::new(FontData::from_owned(bytes)));
            bold_chain.push("system_bold".to_owned());
            break;
        }
    }
    if let Some(prop) = fonts.families.get(&FontFamily::Proportional) {
        bold_chain.extend(prop.iter().cloned());
    }
    fonts
        .families
        .insert(FontFamily::Name(BOLD_FONT_FAMILY.into()), bold_chain);
    ctx.set_fonts(fonts);
}

fn text_format_for(style: &TextStyle, visuals: &Visuals, base_size: f32) -> TextFormat {
    let fg = match style.color {
        Some([r, g, b]) => Color32::from_rgb(r, g, b),
        None => visuals.strong_text_color(),
    };
    let family = if style.code {
        FontFamily::Monospace
    } else if style.bold || style.size == TextSize::Heading {
        FontFamily::Name(BOLD_FONT_FAMILY.into())
    } else {
        FontFamily::Proportional
    };
    let font_size = base_size * style.size.scale();
    let background = if style.code {
        if visuals.dark_mode {
            Color32::from_rgba_unmultiplied(255, 255, 255, 18)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 14)
        }
    } else {
        Color32::TRANSPARENT
    };

    TextFormat {
        font_id: FontId::new(font_size, family),
        color: fg,
        background,
        italics: style.italic,
        underline: if style.underline {
            Stroke::new(1.0, fg)
        } else {
            Stroke::NONE
        },
        strikethrough: if style.strikethrough {
            Stroke::new(1.0, fg)
        } else {
            Stroke::NONE
        },
        ..Default::default()
    }
}

fn push_html_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => {}
            '\n' => out.push_str("<br>"),
            c => out.push(c),
        }
    }
}

fn push_styled_html(out: &mut String, text: &str, style: &TextStyle) {
    let mut css = String::new();
    if let Some([r, g, b]) = style.color {
        css.push_str(&format!("color:rgb({r},{g},{b});"));
    }
    match style.size {
        TextSize::Small => css.push_str("font-size:0.85em;"),
        TextSize::Normal => {}
        TextSize::Heading => css.push_str("font-size:1.35em;font-weight:bold;"),
    }
    let has_span = !css.is_empty();
    if has_span {
        out.push_str(&format!("<span style=\"{css}\">"));
    }
    if style.bold {
        out.push_str("<strong>");
    }
    if style.italic {
        out.push_str("<em>");
    }
    if style.underline {
        out.push_str("<u>");
    }
    if style.strikethrough {
        out.push_str("<s>");
    }
    if style.code {
        out.push_str("<code>");
    }

    push_html_escaped(out, text);

    if style.code {
        out.push_str("</code>");
    }
    if style.strikethrough {
        out.push_str("</s>");
    }
    if style.underline {
        out.push_str("</u>");
    }
    if style.italic {
        out.push_str("</em>");
    }
    if style.bold {
        out.push_str("</strong>");
    }
    if has_span {
        out.push_str("</span>");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_merge_runs() {
        let mut doc = RichTextDoc::new("hello world", vec![]);
        doc.modify_range(0, 5, |s| s.bold = true);
        doc.modify_range(5, 11, |s| s.bold = true);
        assert_eq!(doc.runs.len(), 1);
        assert_eq!((doc.runs[0].start, doc.runs[0].end), (0, 11));

        doc.modify_range(2, 8, |s| s.italic = true);
        assert_eq!(doc.runs.len(), 3);
        assert!(doc.range_all(0, 11, |s| s.bold));
        assert!(doc.range_all(2, 8, |s| s.italic));
        assert!(!doc.range_all(0, 11, |s| s.italic));
    }

    #[test]
    fn reconcile_edit_shifts_and_styles_insertions() {
        let mut doc = RichTextDoc::new("hello world", vec![]);
        doc.modify_range(6, 11, |s| s.bold = true);

        let old = doc.text.clone();
        doc.text = "hello brave world".into();
        let italic = TextStyle {
            italic: true,
            ..Default::default()
        };
        doc.reconcile_edit(&old, italic);

        assert_eq!(doc.style_at(6), italic);
        assert_eq!(&doc.text[12..17], "world");
        assert!(doc.style_at(12).bold);
        assert!(!doc.style_at(12).italic);
    }

    #[test]
    fn html_and_cf_html_offsets_are_exact() {
        let mut doc = RichTextDoc::new("Hi <you>\nLine 2", vec![]);
        doc.modify_range(0, 2, |s| {
            s.bold = true;
            s.color = Some([210, 55, 55]);
        });
        let frag = doc.to_html_fragment();
        assert_eq!(
            frag,
            "<span style=\"color:rgb(210,55,55);\"><strong>Hi</strong></span> &lt;you&gt;<br>Line 2"
        );

        let cf = doc.to_cf_html();
        let parse_off = |key: &str| -> usize {
            cf.lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap()
                .parse()
                .unwrap()
        };
        let sh = parse_off("StartHTML:");
        let eh = parse_off("EndHTML:");
        let sf = parse_off("StartFragment:");
        let ef = parse_off("EndFragment:");
        assert_eq!(&cf[sf..ef], frag);
        assert!(cf[sh..eh].starts_with("<html><body>"));
        assert!(cf[sh..eh].ends_with("</body></html>"));
    }

    #[test]
    fn binary_round_trip_and_truncation() {
        let mut doc = RichTextDoc::new("héllo 😀 world", vec![]);
        doc.modify_range(0, 6, |s| {
            s.bold = true;
            s.size = TextSize::Heading;
        });
        doc.modify_range(7, 11, |s| {
            s.italic = true;
            s.color = Some([10, 20, 30]);
        });
        let bytes = doc.encode_bytes();
        assert_eq!(RichTextDoc::decode_bytes(&bytes), Some(doc));
        for n in 0..bytes.len() {
            assert!(
                RichTextDoc::decode_bytes(&bytes[..n]).is_none(),
                "accepted truncated rich text at {n}"
            );
        }
    }
}
