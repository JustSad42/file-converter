//! The file list: one row per file with size, live status/progress and result.

use std::collections::HashSet;
use std::path::PathBuf;

use egui::{Align2, Color32, FontId, Key, Modifiers, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_extras::{Column, TableBuilder};

use crate::formats::{human_size, pct_text, Kind, AUDIO_OUT, IMAGE_OUT, PDF_OUT, VIDEO_AUDIO_OUT, VIDEO_OUT};
use crate::jobs::{Event, Job, Status};
use crate::ui::{kind_color, pal};
use crate::winutil;

pub fn override_choices(kind: Kind) -> Vec<(String, String)> {
    let v = |a: &[(&str, &str)]| a.iter().map(|(k, l)| (k.to_string(), l.to_string())).collect::<Vec<_>>();
    match kind {
        Kind::Image => v(IMAGE_OUT),
        Kind::Video => {
            let mut o: Vec<(String, String)> = v(VIDEO_OUT).into_iter().filter(|(k, _)| k != "same").collect();
            o.extend(VIDEO_AUDIO_OUT.iter().map(|(k, l)| (k.to_string(), format!("{l} (audio)"))));
            o.push(("gif".into(), "GIF".into()));
            o
        }
        Kind::Audio => v(AUDIO_OUT),
        Kind::Pdf => v(PDF_OUT).into_iter().filter(|(k, _)| k != "merge").collect(),
    }
}

pub fn override_label(kind: Kind, fmt: &str) -> String {
    override_choices(kind).into_iter().find(|(k, _)| k == fmt).map(|(_, l)| l).unwrap_or_else(|| fmt.to_uppercase())
}

pub enum TableEvent {
    EditMedia(u64),
    EditImage(u64),
    Preview(u64),
    OverrideChanged(u64),
    Copied(String),
    Changed,
}

#[derive(Default)]
pub struct JobList {
    pub jobs: Vec<Job>,
    pub selected: HashSet<u64>,
    anchor: Option<usize>,
}

impl JobList {
    /// Add jobs (files already in the list are skipped). Returns how many were added.
    pub fn add(&mut self, jobs: Vec<Job>) -> usize {
        let mut existing: HashSet<PathBuf> = self.jobs.iter().map(|j| j.src.clone()).collect();
        let mut n = 0;
        for j in jobs {
            if existing.insert(j.src.clone()) {
                self.jobs.push(j);
                n += 1;
            }
        }
        n
    }

    pub fn get(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    pub fn selected_jobs(&self) -> Vec<&Job> {
        self.jobs.iter().filter(|j| self.selected.contains(&j.id)).collect()
    }

    pub fn select_only(&mut self, id: u64) {
        self.selected.clear();
        self.selected.insert(id);
    }

    pub fn remove(&mut self, ids: &[u64]) {
        self.jobs.retain(|j| !(ids.contains(&j.id) && j.status != Status::Running));
        let left: HashSet<u64> = self.jobs.iter().map(|j| j.id).collect();
        self.selected.retain(|id| left.contains(id));
        self.anchor = None;
    }

    pub fn clear(&mut self) {
        self.jobs.retain(|j| j.status == Status::Running);
        self.selected.clear();
        self.anchor = None;
    }

    pub fn move_selected(&mut self, delta: i32) {
        let n = self.jobs.len() as i32;
        let mut idx: Vec<i32> = (0..n).filter(|i| self.selected.contains(&self.jobs[*i as usize].id)).collect();
        if delta > 0 {
            idx.reverse();
        }
        for i in idx {
            let j = i + delta;
            if (0..n).contains(&j) && !self.selected.contains(&self.jobs[j as usize].id) {
                self.jobs.swap(i as usize, j as usize);
            }
        }
    }

    pub fn mark_waiting(&mut self, ids: &[u64]) {
        for j in self.jobs.iter_mut().filter(|j| ids.contains(&j.id)) {
            j.status = Status::Waiting;
            j.out = None;
            j.note.clear();
            j.error.clear();
            j.progress = None;
        }
    }

    pub fn apply(&mut self, e: &Event) {
        match e {
            Event::Started(id) => {
                if let Some(j) = self.get_mut(*id) {
                    j.status = Status::Running;
                    j.progress = Some(0.0);
                }
            }
            Event::Progress(id, p) => {
                if let Some(j) = self.get_mut(*id) {
                    j.progress = Some(*p);
                }
            }
            Event::Finished { id, status, out, note } => {
                if let Some(j) = self.get_mut(*id) {
                    j.status = *status;
                    j.progress = None;
                    j.out = out.clone();
                    j.out_size = out.as_ref().and_then(|o| std::fs::metadata(o).ok()).map(|m| m.len()).unwrap_or(0);
                    j.note = note.clone();
                    j.error = if *status == Status::Failed { note.clone() } else { String::new() };
                }
            }
            Event::AllDone => {}
        }
    }

    fn status_text(j: &Job) -> (String, String, Kindish) {
        match j.status {
            Status::Waiting => {
                let mut bits = vec![];
                if !j.fmt.is_empty() {
                    bits.push(format!("→ {}", override_label(j.kind, &j.fmt)));
                }
                for d in [j.edit.describe(), j.img_edit.describe()] {
                    if !d.is_empty() {
                        bits.push(d);
                    }
                }
                if bits.is_empty() {
                    ("Waiting".into(), String::new(), Kindish::Muted)
                } else {
                    (format!("Waiting  ·  {}", bits.join("  ")), String::new(), Kindish::Accent)
                }
            }
            Status::Running => (String::new(), String::new(), Kindish::Muted),
            Status::Done => {
                let s = if j.note.is_empty() { "✓  Done".to_string() } else { format!("✓  Done  ·  {}", j.note) };
                let r = if j.size > 0 { format!("{}   {}", human_size(j.out_size as f64), pct_text(j.out_size, j.size)) } else { human_size(j.out_size as f64) };
                (s, r, Kindish::Success)
            }
            Status::Skipped => (format!("Skipped  ·  {}", j.note), String::new(), Kindish::Muted),
            Status::Cancelled => ("Cancelled".into(), String::new(), Kindish::Muted),
            Status::Failed => (format!("✕  {}", j.note), "Failed".into(), Kindish::Danger),
        }
    }

    /// Draw the list. `interactive`: the main window's list (drop target, editing, reordering).
    pub fn show(&mut self, ui: &mut Ui, interactive: bool) -> Vec<TableEvent> {
        let mut events = vec![];
        let p = pal(ui);
        if self.jobs.is_empty() {
            if interactive {
                empty_state(ui);
            }
            return events;
        }
        // keyboard: Delete, Alt+Up/Down, Ctrl+A (unless a text field has focus)
        if interactive && !ui.ctx().egui_wants_keyboard_input() {
            let (del, up, down, all) = ui.ctx().input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Delete),
                    i.consume_key(Modifiers::ALT, Key::ArrowUp),
                    i.consume_key(Modifiers::ALT, Key::ArrowDown),
                    i.consume_key(Modifiers::COMMAND, Key::A),
                )
            });
            if del && !self.selected.is_empty() {
                let ids: Vec<u64> = self.selected.iter().copied().collect();
                self.remove(&ids);
                events.push(TableEvent::Changed);
            }
            if up {
                self.move_selected(-1);
            }
            if down {
                self.move_selected(1);
            }
            if all {
                self.selected = self.jobs.iter().map(|j| j.id).collect();
            }
        }
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut double: Option<u64> = None;
        let mut menu_actions: Vec<MenuAction> = vec![];
        let n = self.jobs.len();
        let selected = self.selected.clone();
        TableBuilder::new(ui)
            .striped(false)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(86.0))
            .column(Column::remainder().at_least(140.0).clip(true))
            .column(Column::exact(150.0).clip(true))
            .auto_shrink([false, false])
            .header(26.0, |mut h| {
                for t in ["File", "Size", "Status", "Result"] {
                    h.col(|ui| {
                        ui.label(RichText::new(t).color(p.muted).strong());
                    });
                }
            })
            .body(|body| {
                body.rows(34.0, n, |mut row| {
                    let i = row.index();
                    let j = &self.jobs[i];
                    row.set_selected(selected.contains(&j.id));
                    let (status, result, tone) = Self::status_text(j);
                    let tone_color = match tone {
                        Kindish::Muted => p.muted,
                        Kindish::Accent => p.accent,
                        Kindish::Success => p.success,
                        Kindish::Danger => p.danger,
                    };
                    row.col(|ui| {
                        let (r, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 5.0, kind_color(&p, j.kind));
                        ui.add(egui::Label::new(crate::formats::file_name(&j.src)).truncate().selectable(false).sense(Sense::hover()))
                            .on_hover_text(format!("{}  ·  {}", j.kind.label(), j.src.display()));
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(8.0);
                            ui.label(RichText::new(human_size(j.size as f64)).color(p.muted));
                        });
                    });
                    row.col(|ui| {
                        if let Some(prog) = j.progress.filter(|_| j.status == Status::Running) {
                            progress_cell(ui, prog, &p);
                        } else {
                            let r = ui.add(egui::Label::new(RichText::new(&status).color(tone_color)).truncate().selectable(false).sense(Sense::hover()));
                            if j.status == Status::Failed || j.status == Status::Skipped || (j.status == Status::Done && j.out.is_some()) {
                                let tip = match (&j.status, &j.out) {
                                    (Status::Done, Some(o)) => format!("Saved as {}{}", o.display(), if j.note.is_empty() { String::new() } else { format!("\n{}", j.note) }),
                                    _ => j.note.clone(),
                                };
                                r.on_hover_text(tip);
                            }
                        }
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(&result).color(if tone == Kindish::Success { p.text } else { tone_color }));
                    });
                    let resp = row.response();
                    if resp.clicked() {
                        clicked = Some((i, resp.ctx.input(|inp| inp.modifiers)));
                    }
                    if resp.double_clicked() {
                        double = Some(j.id);
                    }
                    resp.context_menu(|ui| {
                        if let Some(a) = row_menu(ui, j, &selected, interactive) {
                            menu_actions.push(a);
                        }
                    });
                });
            });
        if let Some((i, m)) = clicked {
            let id = self.jobs[i].id;
            if m.shift {
                let a = self.anchor.unwrap_or(i);
                let (lo, hi) = (a.min(i), a.max(i));
                if !m.command {
                    self.selected.clear();
                }
                self.selected.extend(self.jobs[lo..=hi].iter().map(|j| j.id));
            } else if m.command {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(i);
            } else {
                self.select_only(id);
                self.anchor = Some(i);
            }
            events.push(TableEvent::Changed);
        }
        if let Some(id) = double {
            if let Some(j) = self.get(id) {
                match (&j.status, &j.out) {
                    (Status::Done, Some(o)) if o.exists() => winutil::reveal(o),
                    _ if interactive && j.kind.is_media() => events.push(TableEvent::EditMedia(id)),
                    _ if interactive && j.kind == Kind::Image => events.push(TableEvent::Preview(id)),
                    _ => winutil::reveal(&j.src),
                }
            }
        }
        for a in menu_actions {
            self.run_menu_action(a, &mut events);
        }
        events
    }

    fn run_menu_action(&mut self, a: MenuAction, events: &mut Vec<TableEvent>) {
        match a {
            MenuAction::EditMedia(id) => events.push(TableEvent::EditMedia(id)),
            MenuAction::EditImage(id) => events.push(TableEvent::EditImage(id)),
            MenuAction::Preview(id) => events.push(TableEvent::Preview(id)),
            MenuAction::Override(ids, fmt) => {
                for id in &ids {
                    if let Some(j) = self.get_mut(*id) {
                        j.fmt = fmt.clone();
                        if !matches!(j.status, Status::Running | Status::Waiting) {
                            j.status = Status::Waiting;
                        }
                    }
                }
                if let Some(id) = ids.first() {
                    events.push(TableEvent::OverrideChanged(*id));
                }
            }
            MenuAction::OpenOut(p) => winutil::open_path(&p),
            MenuAction::Reveal(p) => winutil::reveal(&p),
            MenuAction::CopyOutputs(id) => {
                let mut outs: Vec<PathBuf> = self
                    .selected_jobs()
                    .into_iter()
                    .filter(|j| j.status == Status::Done)
                    .filter_map(|j| j.out.clone())
                    .collect();
                if outs.is_empty() || !self.selected.contains(&id) {
                    outs = self.get(id).and_then(|j| j.out.clone()).into_iter().collect();
                }
                let what = crate::clip::copy_files(&outs);
                if !what.is_empty() {
                    events.push(TableEvent::Copied(what));
                }
            }
            MenuAction::CopyError(e) => crate::clip::copy_text(&e),
            MenuAction::Move(d) => self.move_selected(d),
            MenuAction::Remove(id) => {
                let ids: Vec<u64> = if self.selected.contains(&id) { self.selected.iter().copied().collect() } else { vec![id] };
                self.remove(&ids);
                events.push(TableEvent::Changed);
            }
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Kindish {
    Muted,
    Accent,
    Success,
    Danger,
}

enum MenuAction {
    EditMedia(u64),
    EditImage(u64),
    Preview(u64),
    Override(Vec<u64>, String),
    OpenOut(PathBuf),
    Reveal(PathBuf),
    CopyOutputs(u64),
    CopyError(String),
    Move(i32),
    Remove(u64),
}

fn row_menu(ui: &mut Ui, j: &Job, selected: &HashSet<u64>, interactive: bool) -> Option<MenuAction> {
    let mut act = None;
    if interactive {
        match j.kind {
            Kind::Video if ui.button("Trim, rotate, audio tracks…").clicked() => act = Some(MenuAction::EditMedia(j.id)),
            Kind::Audio if ui.button("Trim…").clicked() => act = Some(MenuAction::EditMedia(j.id)),
            Kind::Image => {
                if ui.button("Crop / rotate / flip… (optional)").clicked() {
                    act = Some(MenuAction::EditImage(j.id));
                }
                if ui.button("Preview with current settings…").clicked() {
                    act = Some(MenuAction::Preview(j.id));
                }
            }
            _ => {}
        }
        ui.menu_button("Convert this file to", |ui| {
            // applies to every selected file of the same kind (or just this one)
            let targets: Vec<u64> = if selected.contains(&j.id) { selected.iter().copied().collect() } else { vec![j.id] };
            let pack = |fmt: &str| MenuAction::Override(targets.clone(), fmt.to_string());
            if ui.selectable_label(j.fmt.is_empty(), "Same as the panel (default)").clicked() {
                act = Some(pack(""));
            }
            ui.separator();
            for (k, l) in override_choices(j.kind) {
                if ui.selectable_label(j.fmt == k, l).clicked() {
                    act = Some(pack(&k));
                }
            }
        });
        ui.separator();
    }
    if let Some(o) = j.out.as_ref().filter(|o| o.exists() && **o != j.src) {
        if ui.button("Open converted file").clicked() {
            act = Some(MenuAction::OpenOut(o.clone()));
        }
        if ui.button("Copy converted file (to paste anywhere)").clicked() {
            act = Some(MenuAction::CopyOutputs(j.id));
        }
        if ui.button("Show converted file in folder").clicked() {
            act = Some(MenuAction::Reveal(o.clone()));
        }
    }
    if ui.button("Show original in folder").clicked() {
        act = Some(MenuAction::Reveal(j.src.clone()));
    }
    if !j.error.is_empty() && ui.button("Copy error message").clicked() {
        act = Some(MenuAction::CopyError(j.error.clone()));
    }
    if interactive {
        ui.separator();
        if ui.add(egui::Button::new("Move up").shortcut_text("Alt+Up")).clicked() {
            act = Some(MenuAction::Move(-1));
        }
        if ui.add(egui::Button::new("Move down").shortcut_text("Alt+Down")).clicked() {
            act = Some(MenuAction::Move(1));
        }
        if ui.add(egui::Button::new("Remove from list").shortcut_text("Del")).clicked() {
            act = Some(MenuAction::Remove(j.id));
        }
    }
    if act.is_some() {
        ui.close();
    }
    act
}

fn progress_cell(ui: &mut Ui, prog: f32, p: &crate::ui::Palette) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::hover());
    let bar_w = (rect.width() - 56.0).max(20.0);
    let bar = egui::Rect::from_min_size(egui::pos2(rect.left(), rect.center().y - 3.0), Vec2::new(bar_w, 6.0));
    let painter = ui.painter();
    painter.rect_filled(bar, 3.0, p.surface2);
    if prog > 0.0 {
        let mut fill = bar;
        fill.set_width((bar.width() * prog).max(6.0));
        painter.rect_filled(fill, 3.0, p.accent);
    }
    let text = if prog > 0.0 { format!("{:.0}%", prog * 100.0) } else { "…".into() };
    painter.text(egui::pos2(bar.right() + 8.0, rect.center().y), Align2::LEFT_CENTER, text, FontId::proportional(13.0), p.muted);
}

/// The "Drop files or folders here" area shown while the list is empty.
fn empty_state(ui: &mut Ui) {
    let p = pal(ui);
    let hover = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    let r = rect.shrink(10.0);
    let painter = ui.painter();
    if hover {
        painter.rect_filled(r, 14.0, p.accent_soft);
    }
    let stroke = Stroke::new(2.0, if hover { p.accent } else { p.border });
    let pts = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
    painter.extend(egui::Shape::dashed_line(&pts, stroke, 4.0, 4.0));
    let _ = StrokeKind::Inside;
    let c = egui::pos2(r.center().x, r.center().y - 46.0);
    painter.circle_filled(c, 30.0, p.accent_soft);
    let s = Stroke::new(3.0, p.accent);
    painter.line_segment([egui::pos2(c.x, c.y + 12.0), egui::pos2(c.x, c.y - 12.0)], s);
    painter.line_segment([egui::pos2(c.x - 10.0, c.y - 2.0), egui::pos2(c.x, c.y - 12.0)], s);
    painter.line_segment([egui::pos2(c.x + 10.0, c.y - 2.0), egui::pos2(c.x, c.y - 12.0)], s);
    painter.text(
        egui::pos2(c.x, c.y + 56.0),
        Align2::CENTER_CENTER,
        if hover { "Release to add" } else { "Drop files or folders here" },
        FontId::new(19.0, egui::FontFamily::Name("bold".into())),
        p.text,
    );
    painter.text(
        egui::pos2(c.x, c.y + 86.0),
        Align2::CENTER_CENTER,
        "Images · Videos · Audio · PDF.  Or press Ctrl+V to paste copied files or a picture.",
        FontId::proportional(13.5),
        p.muted,
    );
    let _ = Color32::TRANSPARENT;
}
