//! Look and feel (light/dark theme that follows Windows), shared widgets, and the window plumbing.

pub mod archive;
pub mod dialogs;
pub mod main_window;
pub mod quick;
pub mod table;

use std::sync::Arc;

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, RichText, Stroke, TextStyle, Ui, Vec2};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle, Win32WindowHandle, WindowsDisplayHandle};

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub surface2: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_soft: Color32,
    pub success: Color32,
    pub danger: Color32,
    pub image: Color32,
    pub video: Color32,
    pub audio: Color32,
    pub pdf: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub const DARK: Palette = Palette {
    bg: hex(0x111318),
    surface: hex(0x1a1d24),
    surface2: hex(0x242832),
    border: hex(0x2f3541),
    text: hex(0xeceff4),
    muted: hex(0x9aa3b2),
    accent: hex(0x5b8cff),
    accent_hover: hex(0x7aa2ff),
    accent_soft: hex(0x1e2a47),
    success: hex(0x3ecf8e),
    danger: hex(0xff6b6b),
    image: hex(0x6c9bff),
    video: hex(0xb48cff),
    audio: hex(0xffa95c),
    pdf: hex(0xff7a7a),
};

pub const LIGHT: Palette = Palette {
    bg: hex(0xf3f5f8),
    surface: hex(0xffffff),
    surface2: hex(0xeef1f5),
    border: hex(0xdde2ea),
    text: hex(0x161b24),
    muted: hex(0x5c6575),
    accent: hex(0x2f6bff),
    accent_hover: hex(0x1f58e6),
    accent_soft: hex(0xe6eeff),
    success: hex(0x12925a),
    danger: hex(0xd33b3b),
    image: hex(0x2f6bff),
    video: hex(0x7c45f5),
    audio: hex(0xcf6a0a),
    pdf: hex(0xd33b3b),
};

pub fn pal(ui: &Ui) -> Palette {
    if ui.visuals().dark_mode {
        DARK
    } else {
        LIGHT
    }
}

pub fn kind_color(p: &Palette, k: crate::formats::Kind) -> Color32 {
    use crate::formats::Kind::*;
    match k {
        Image => p.image,
        Video => p.video,
        Audio => p.audio,
        Pdf => p.pdf,
    }
}

fn visuals(p: &Palette, dark: bool) -> egui::Visuals {
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = p.surface2;
    v.faint_bg_color = p.surface2;
    v.override_text_color = Some(p.text);
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.error_fg_color = p.danger;
    let r = CornerRadius::same(8);
    for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open, &mut v.widgets.noninteractive] {
        w.corner_radius = r;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.weak_bg_fill = p.surface2;
    v.widgets.inactive.bg_fill = p.surface2;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.hovered.weak_bg_fill = p.surface2;
    v.widgets.hovered.bg_fill = p.surface2;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.active.weak_bg_fill = p.border;
    v.widgets.active.bg_fill = p.accent;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.open.weak_bg_fill = p.surface2;
    v.slider_trailing_fill = true;
    v
}

fn read_font(name: &str) -> Option<Vec<u8>> {
    let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into()).join("Fonts");
    std::fs::read(dir.join(name)).ok()
}

/// Segoe UI (what Windows itself uses), with Segoe UI Symbol for arrows and icons.
pub fn setup(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut regular = vec![];
    let mut bold = vec![];
    if let Some(d) = read_font("segoeui.ttf") {
        fonts.font_data.insert("segoe".into(), Arc::new(FontData::from_owned(d)));
        regular.push("segoe".to_string());
    }
    if let Some(d) = read_font("seguisb.ttf") {
        fonts.font_data.insert("segoe-sb".into(), Arc::new(FontData::from_owned(d)));
        bold.push("segoe-sb".to_string());
    }
    if let Some(d) = read_font("seguisym.ttf") {
        fonts.font_data.insert("segoe-sym".into(), Arc::new(FontData::from_owned(d)));
    }
    let prop = fonts.families.entry(FontFamily::Proportional).or_default();
    let defaults = prop.clone();
    let mut list = regular.clone();
    list.push("segoe-sym".into());
    list.extend(defaults.iter().cloned());
    *prop = list.into_iter().filter(|n| fonts.font_data.contains_key(n)).collect();
    let mut b = if bold.is_empty() { regular } else { bold };
    b.push("segoe-sym".into());
    b.extend(defaults);
    let b: Vec<String> = b.into_iter().filter(|n| fonts.font_data.contains_key(n)).collect();
    fonts.families.insert(FontFamily::Name("bold".into()), b);
    ctx.set_fonts(fonts);

    ctx.set_visuals_of(egui::Theme::Dark, visuals(&DARK, true));
    ctx.set_visuals_of(egui::Theme::Light, visuals(&LIGHT, false));
    ctx.set_theme(egui::ThemePreference::System);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.interact_size.y = 30.0;
        s.spacing.slider_width = 220.0;
        s.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
        s.text_styles.insert(TextStyle::Heading, FontId::new(22.0, FontFamily::Name("bold".into())));
        s.interaction.tooltip_delay = 0.4;
    });
}

pub fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(FontFamily::Name("bold".into())).size(size)
}

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = pal(ui);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(14))
        .show(ui, add)
        .inner
}

pub fn section(ui: &mut Ui, text: &str) {
    let p = pal(ui);
    ui.add_space(4.0);
    ui.label(bold(text.to_uppercase(), 11.5).color(p.muted));
}

pub fn hint(ui: &mut Ui, text: &str) {
    let p = pal(ui);
    ui.add(egui::Label::new(RichText::new(text).color(p.muted).size(13.0)).wrap());
}

pub fn muted(ui: &mut Ui, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.label(RichText::new(text).color(p.muted))
}

pub fn info_box(ui: &mut Ui, text: &str) {
    let p = pal(ui);
    egui::Frame::new().fill(p.accent_soft).corner_radius(CornerRadius::same(10)).inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(text).wrap());
    });
}

pub fn primary(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let p = pal(ui);
    let fill = if enabled { p.accent } else { p.surface2 };
    let color = if enabled { Color32::WHITE } else { p.muted };
    ui.add_enabled(
        enabled,
        egui::Button::new(bold(text, 15.0).color(color)).fill(fill).stroke(Stroke::NONE).corner_radius(10).min_size(Vec2::new(120.0, 42.0)),
    )
}

pub fn primary_small(ui: &mut Ui, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.add(egui::Button::new(bold(text, 14.0).color(Color32::WHITE)).fill(p.accent).stroke(Stroke::NONE))
}

pub fn ghost(ui: &mut Ui, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.add(egui::Button::new(RichText::new(text).color(p.muted)).frame(false))
}

/// A grid of toggle buttons - one choice, easy to scan.
pub fn chips(ui: &mut Ui, items: &[(&str, &str)], current: &mut String, columns: usize) -> bool {
    let p = pal(ui);
    let mut changed = false;
    let gap = 6.0;
    let w = ((ui.available_width() - gap * (columns as f32 - 1.0)) / columns as f32).floor();
    for row in items.chunks(columns) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (key, label) in row {
                let on = current == key;
                let text = bold(*label, 14.0).color(if on { p.accent } else { p.text });
                let b = egui::Button::new(text)
                    .fill(if on { p.accent_soft } else { p.surface2 })
                    .stroke(Stroke::new(1.0, if on { p.accent } else { Color32::TRANSPARENT }))
                    .min_size(Vec2::new(w, 34.0));
                if ui.add_sized([w, 34.0], b).clicked() && !on {
                    *current = key.to_string();
                    changed = true;
                }
            }
        });
    }
    changed
}

pub fn combo<T: PartialEq + Clone>(ui: &mut Ui, id: &str, value: &mut T, items: &[(T, String)], width: f32) -> bool {
    let current = items.iter().find(|(v, _)| v == value).map(|(_, l)| l.clone()).unwrap_or_default();
    let mut changed = false;
    egui::ComboBox::from_id_salt(id).selected_text(current).width(width).show_ui(ui, |ui| {
        for (v, l) in items {
            if ui.selectable_label(v == value, l.as_str()).clicked() && v != value {
                *value = v.clone();
                changed = true;
            }
        }
    });
    changed
}

/// A small number field (digits only). Returns true when edited.
pub fn num_edit(ui: &mut Ui, text: &mut String, placeholder: &str, width: f32, enabled: bool) -> bool {
    let r = ui.add_enabled(enabled, egui::TextEdit::singleline(text).hint_text(placeholder).desired_width(width).align(egui::Align2::CENTER_TOP));
    if r.changed() {
        text.retain(|c| c.is_ascii_digit());
        text.truncate(6);
        return true;
    }
    false
}

pub fn num(text: &str) -> i64 {
    text.trim().parse::<i64>().unwrap_or(0).max(0)
}

// ---------------------------------------------------------------- window handle for native dialogs

#[derive(Clone, Copy, Default)]
pub struct Hwnd(pub isize);

impl HasWindowHandle for Hwnd {
    fn window_handle(&self) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        let n = std::num::NonZeroIsize::new(self.0).ok_or(raw_window_handle::HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(n));
        Ok(unsafe { raw_window_handle::WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for Hwnd {
    fn display_handle(&self) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(unsafe { raw_window_handle::DisplayHandle::borrow_raw(RawDisplayHandle::Windows(WindowsDisplayHandle::new())) })
    }
}

pub fn hwnd_of(h: &impl HasWindowHandle) -> isize {
    match h.window_handle().map(|w| w.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
        _ => 0,
    }
}

impl Hwnd {
    fn dialog(&self, title: &str, text: &str) -> rfd::MessageDialog {
        let d = rfd::MessageDialog::new().set_title(title).set_description(text);
        if self.0 != 0 {
            d.set_parent(self)
        } else {
            d
        }
    }

    pub fn ask(&self, text: &str) -> bool {
        matches!(
            self.dialog("File Converter", text).set_buttons(rfd::MessageButtons::YesNo).set_level(rfd::MessageLevel::Info).show(),
            rfd::MessageDialogResult::Yes
        )
    }

    pub fn ask_custom(&self, title: &str, text: &str, yes: &str, no: &str) -> bool {
        let r = self
            .dialog(title, text)
            .set_buttons(rfd::MessageButtons::OkCancelCustom(yes.into(), no.into()))
            .set_level(rfd::MessageLevel::Info)
            .show();
        matches!(r, rfd::MessageDialogResult::Ok) || matches!(&r, rfd::MessageDialogResult::Custom(s) if s == yes)
    }

    pub fn warn(&self, text: &str) {
        self.dialog("File Converter", text).set_level(rfd::MessageLevel::Warning).set_buttons(rfd::MessageButtons::Ok).show();
    }

    pub fn info(&self, text: &str) {
        self.dialog("File Converter", text).set_level(rfd::MessageLevel::Info).set_buttons(rfd::MessageButtons::Ok).show();
    }

    pub fn files(&self, title: &str) -> Vec<std::path::PathBuf> {
        let d = rfd::FileDialog::new().set_title(title);
        let d = if self.0 != 0 { d.set_parent(self) } else { d };
        d.pick_files().unwrap_or_default()
    }

    pub fn folder(&self, title: &str) -> Option<std::path::PathBuf> {
        let d = rfd::FileDialog::new().set_title(title);
        let d = if self.0 != 0 { d.set_parent(self) } else { d };
        d.pick_folder()
    }

    pub fn picture(&self, title: &str) -> Option<std::path::PathBuf> {
        let d = rfd::FileDialog::new().set_title(title).add_filter("Pictures", &["png", "jpg", "jpeg", "webp", "bmp", "gif"]);
        let d = if self.0 != 0 { d.set_parent(self) } else { d };
        d.pick_file()
    }
}

/// The app icon (embedded), for the window and the header.
pub fn icon_rgba(size: u32) -> Option<image::RgbaImage> {
    let ico = include_bytes!("../../../assets/icon.ico");
    let img = image::load_from_memory_with_format(ico, image::ImageFormat::Ico).ok()?;
    Some(img.resize(size, size, image::imageops::FilterType::Lanczos3).to_rgba8())
}

pub fn texture(ctx: &egui::Context, name: &str, img: &image::RgbaImage) -> egui::TextureHandle {
    let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    ctx.load_texture(name, ci, egui::TextureOptions::LINEAR)
}

/// Taskbar progress, created lazily once the window handle is known.
pub struct Taskbar {
    inner: Option<crate::winutil::TaskbarProgress>,
    hwnd: isize,
}

impl Taskbar {
    pub fn new(hwnd: isize) -> Self {
        Self { inner: None, hwnd }
    }

    fn get(&mut self) -> Option<&crate::winutil::TaskbarProgress> {
        if self.inner.is_none() && self.hwnd != 0 {
            self.inner = Some(crate::winutil::TaskbarProgress::new(self.hwnd));
        }
        self.inner.as_ref()
    }

    pub fn set(&mut self, f: f64) {
        if let Some(t) = self.get() {
            t.set(f, 1.0);
        }
    }

    pub fn error(&mut self) {
        if let Some(t) = self.get() {
            t.error();
        }
    }

    pub fn clear(&mut self) {
        if let Some(t) = self.get() {
            t.clear();
        }
    }
}

/// Flash the taskbar button to say "done" (like Qt's QApplication.alert).
pub fn flash(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{FlashWindowEx, FLASHWINFO, FLASHW_TIMERNOFG, FLASHW_TRAY};
    if hwnd == 0 {
        return;
    }
    let fi = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd: windows::Win32::Foundation::HWND(hwnd as *mut _),
        dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
        uCount: 3,
        dwTimeout: 0,
    };
    unsafe {
        let _ = FlashWindowEx(&fi);
    }
}

pub fn native_options(title: &str, size: [f32; 2], min: [f32; 2], visible: bool, remember_size: bool) -> eframe::NativeOptions {
    let mut vp = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_min_inner_size(min)
        .with_drag_and_drop(true)
        .with_visible(visible)
        .with_app_id(if remember_size { "FileConverter.App" } else { "FileConverter.Quick" });
    if let Some(img) = icon_rgba(64) {
        vp = vp.with_icon(egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() });
    }
    eframe::NativeOptions { viewport: vp, persist_window: remember_size, renderer: eframe::Renderer::Glow, ..Default::default() }
}
