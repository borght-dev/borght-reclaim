mod rows;
mod selection;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use eframe::egui::{
    self, Align, Align2, FontId, Layout, Rect, Response, RichText, Sense, Stroke, Ui,
};

use super::{theme, Intent};
use crate::clean::{CleanProgress, CleanReport, Outcome};
use crate::format;
use crate::history::{CleanProblem, History, KeptHistory, RecentCleanups};
use crate::plan::{Config, KeptGroup, Plan, Section, Stuck};
use crate::scan::Tree;
use crate::winfs::VolumeSpace;
use rows::*;
pub(super) use rows::{file_list, standard_button};
pub(super) use selection::Pick;
use selection::Selection;

const FAILURES_SHOWN: usize = 6;
const ASIDE_WIDTH: f32 = 300.0;
const COLUMN_GAP: f32 = 28.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Ready,
    Look,
    InUse,
    Kept,
}

#[derive(Default)]
pub struct PlanView {
    selection: Selection,
    in_use_open: bool,
    kept_open: bool,
    confirming: Option<usize>,
    recent: RecentCleanups,
    kept_history: BTreeMap<KeptGroup, KeptHistory>,
    problems: HashMap<usize, CleanProblem>,
    history_error: Option<String>,
}

impl PlanView {
    pub fn adopt(&mut self, tree: &Tree, plan: &Plan, complete: bool, history: &History) {
        self.confirming = None;
        self.selection.adopt(tree, plan, complete);
        self.problems.clear();
        // Keep database reads out of the paint loop.
        for &index in self.selection.rows.stuck.get(&Stuck::HalfRemoved).into_iter().flatten() {
            if let Some(folder) = plan.candidates[index].occupancy_root.as_deref() {
                match history.last_failed_or_skipped_under(folder) {
                    Ok(Some(problem)) => {
                        self.problems.insert(index, problem);
                    }
                    Ok(None) => {}
                    Err(error) => self.history_error = Some(error.to_string()),
                }
            }
        }
    }

    pub fn clear_current(&mut self) {
        self.confirming = None;
        self.selection.clear_current();
    }

    pub fn read_history(&mut self, history: &History) {
        self.history_error = None;
        match history.recent_cleanups(5) {
            Ok(recent) => self.recent = recent,
            Err(error) => self.history_error = Some(error.to_string()),
        }
        match history.usually_kept_history() {
            Ok(groups) => self.kept_history = groups,
            Err(error) => self.history_error = Some(error.to_string()),
        }
    }

    pub fn selection(&self) -> Vec<bool> {
        self.selection.selected()
    }

    pub fn show_summary(
        &self,
        ui: &mut Ui,
        tree: &Tree,
        plan: &Plan,
        volume: Option<VolumeSpace>,
        drive: &str,
        can_clean: bool,
    ) -> Option<Intent> {
        let selected = self.selection();
        let freed = plan.frees_together(tree, |index| selected[index]);
        let count = self.selection.selected_rows();
        let warned = self
            .selection
            .rows
            .stuck
            .get(&Stuck::UnsavedWork)
            .map_or(0, |indices| indices.iter().filter(|&&index| selected[index]).count());
        let mut intent = None;
        split_row(
            ui,
            260.0,
            420.0,
            24.0,
            |ui| {
                if let Some(volume) = volume {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(mono(format::bytes(volume.free_bytes), 24.0, theme::REVIEW));
                        muted(ui, format!("free on {drive} now"));
                        free_space_arrow(ui);
                        ui.label(mono(
                            format::bytes(volume.free_bytes.saturating_add(freed)),
                            24.0,
                            theme::SAFE,
                        ));
                        muted(ui, "after this clean-up");
                    });
                    volume_bar(ui, volume, freed);
                    ui.horizontal_wrapped(|ui| {
                        for (color, label) in [
                            (theme::USED, "in use"),
                            (theme::SAFE, "this clean-up"),
                            (theme::BORDER, "free"),
                        ] {
                            let (key, _) =
                                ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                            ui.painter().rect_filled(key, 2.0, color);
                            muted(ui, label);
                            ui.add_space(8.0);
                        }
                    });
                }
                if warned > 0 {
                    let noun = if warned == 1 { "worktree" } else { "worktrees" };
                    label(
                        ui,
                        RichText::new(format!(
                    "Includes unsaved files from {warned} {noun}, each list confirmed by you."
                ))
                        .size(12.0)
                        .color(theme::SOFT_RED),
                    );
                }
            },
            |ui| {
                let noun = if count == 1 { "item" } else { "items" };
                let text = format!(
                    "Clean {} {noun} · {}",
                    format::count(count as u64),
                    format::bytes(freed)
                );
                let button = egui::Button::new(
                    RichText::new(text).strong().size(15.0).color(theme::BACKGROUND),
                )
                .fill(theme::SAFE)
                .stroke(Stroke::NONE)
                .corner_radius(8.0)
                .min_size(egui::vec2(260.0, 48.0));
                let clean = ui
                    .with_layout(Layout::top_down(Align::Center), |ui| {
                        ui.add_enabled(can_clean && count > 0, button)
                    })
                    .inner;
                if clean.clicked() {
                    let chosen = selected
                        .iter()
                        .enumerate()
                        .filter_map(|(index, &on)| on.then_some(index))
                        .collect();
                    intent = Some(Intent::Clean { chosen, freed });
                }
            },
        );
        intent
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        tree: &Tree,
        plan: &Plan,
        config: &Config,
        editable: bool,
    ) -> Vec<Intent> {
        let mut intents = Vec::new();
        let sizes = ListSizes::new(&self.selection, tree, plan);
        let destination = self.show_tiles(ui, &sizes);
        self.in_use_open |= destination == Some(Destination::InUse);
        self.kept_open |= destination == Some(Destination::Kept);

        ui.add_space(14.0);
        let list_width = ui.available_width() - ASIDE_WIDTH - COLUMN_GAP;
        let height = ui.available_height();
        let spacing = ui.spacing().item_spacing;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = COLUMN_GAP;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = spacing;
                ui.set_width(list_width);
                egui::ScrollArea::vertical()
                    .id_salt(("decision-list", tree.root_path()))
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let ready =
                            self.show_ready(ui, plan, config, &sizes, editable, &mut intents);
                        ui.add_space(26.0);
                        let stuck =
                            self.show_stuck(ui, plan, config, sizes.stuck, editable, &mut intents);
                        ui.add_space(26.0);
                        let in_use = self.show_in_use(ui, tree, plan, sizes.in_use);
                        ui.add_space(24.0);
                        let kept =
                            self.show_kept(ui, plan, config, sizes.kept, editable, &mut intents);
                        ui.add_space(24.0);
                        if let Some(destination) = destination {
                            let section = match destination {
                                Destination::Ready => ready,
                                Destination::Look => stuck,
                                Destination::InUse => in_use,
                                Destination::Kept => kept,
                            };
                            section.scroll_to_me(Some(Align::Min));
                        }
                    });
            });
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = spacing;
                ui.set_width(ASIDE_WIDTH);
                egui::ScrollArea::vertical()
                    .id_salt("recent-cleanups")
                    .max_height(height)
                    .show(ui, |ui| self.show_history(ui));
            });
        });
        intents
    }

    fn show_tiles(&self, ui: &mut Ui, sizes: &ListSizes) -> Option<Destination> {
        let stuck = self.selection.rows.stuck.values().map(Vec::len).sum::<usize>();
        let noun = if stuck == 1 { "worktree" } else { "worktrees" };
        let tiles = [
            (Destination::Ready, "Ready to remove, ticked".to_owned(), sizes.ready, theme::SAFE),
            (
                Destination::Look,
                format!("Needs a look, {stuck} stuck {noun}"),
                sizes.stuck,
                theme::REVIEW,
            ),
            (Destination::InUse, "In use now".to_owned(), sizes.in_use, theme::SOFT_RED),
            (
                Destination::Kept,
                "Usually kept, folded away".to_owned(),
                sizes.kept,
                theme::SOFT_TEXT,
            ),
        ];
        let width = (ui.available_width() - 30.0) / 4.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            let mut destination = None;
            for (section, title, size, color) in tiles {
                let bytes = format::bytes(size);
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(width, 65.0), Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!("{title}, {bytes}"),
                    )
                });
                let fill = if response.hovered() { theme::BORDER } else { theme::RAISED };
                ui.painter().rect_filled(rect, 8.0, fill);
                if response.has_focus() {
                    ui.painter().rect_stroke(
                        rect,
                        8.0,
                        Stroke::new(1.0_f32, theme::ACCENT),
                        egui::StrokeKind::Inside,
                    );
                }
                ui.painter().text(
                    rect.min + egui::vec2(14.0, 11.0),
                    Align2::LEFT_TOP,
                    title,
                    FontId::proportional(12.0),
                    theme::MUTED,
                );
                ui.painter().text(
                    rect.min + egui::vec2(14.0, 31.0),
                    Align2::LEFT_TOP,
                    bytes,
                    FontId::monospace(20.0),
                    color,
                );
                if response.clicked() {
                    destination = Some(section);
                }
            }
            destination
        })
        .inner
    }

    fn show_ready(
        &mut self,
        ui: &mut Ui,
        plan: &Plan,
        config: &Config,
        sizes: &ListSizes,
        editable: bool,
        intents: &mut Vec<Intent>,
    ) -> Response {
        let header = ui
            .horizontal(|ui| {
                section_name(ui, "READY TO REMOVE", theme::SAFE);
                ui.label(mono(format::bytes(sizes.ready), 13.0, theme::TEXT).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let none = ui.add_enabled(editable, standard_button("none", 32.0)).clicked();
                    let defaults =
                        ui.add_enabled(editable, standard_button("defaults", 32.0)).clicked();
                    if none || defaults {
                        self.confirming = None;
                        intents.extend(
                            self.selection
                                .reset(plan, defaults)
                                .into_iter()
                                .map(|(index, pick)| Intent::SelectionChanged(index, pick)),
                        );
                    }
                });
            })
            .response;
        let hours = config.build_output_idle_hours;
        let minutes = config.active_within_minutes;
        prose(ui, format!(
            "Ticked for you: everything rated safe, worktrees whose pull request merged at their exact commit, worktrees pushed or in another local branch after {hours} hours idle, and build output with no running process and no edit for {minutes} minutes. A worktree whose T3 thread is still open stays unticked."
        ));
        let worktrees = &self.selection.rows.worktrees;
        let other = &self.selection.rows.other_ready;
        if worktrees.is_empty() && other.is_empty() {
            muted(ui, "Nothing is ready to remove right now.");
        }
        if !worktrees.is_empty() {
            group_heading(
                ui,
                "Finished worktrees",
                &format!("{} · one row per worktree, its build output included", worktrees.len()),
                sizes.worktrees,
            );
        }
        let mut picks = Vec::new();
        for &index in worktrees {
            let build = &self.selection.rows.build[&index];
            if let Some(pick) = ui
                .push_id(index, |ui| {
                    worktree_row(
                        ui,
                        &plan.candidates[index],
                        build.bytes,
                        self.selection.pick(index),
                        editable,
                    )
                })
                .inner
            {
                picks.push((index, pick));
            }
        }
        if !other.is_empty() {
            group_heading(
                ui,
                "Build output and caches",
                &format!("{} · rebuilt or downloaded again when needed", other.len()),
                sizes.other_ready,
            );
        }
        self.checkbox_rows(ui, plan, other, editable, &mut picks);
        self.apply_picks(plan, picks, intents);
        header
    }

    fn show_stuck(
        &mut self,
        ui: &mut Ui,
        plan: &Plan,
        config: &Config,
        total: u64,
        editable: bool,
        intents: &mut Vec<Intent>,
    ) -> Response {
        let header = ui
            .horizontal(|ui| {
                section_name(ui, "NEEDS A LOOK", theme::REVIEW);
                ui.label(mono(format::bytes(total), 13.0, theme::TEXT).strong());
            })
            .response;
        let days = config.worktree_idle_days;
        prose(ui, format!(
            "Worktrees idle for {days} days or more that Reclaim will not remove by itself. Each row says what holds it back, so you can decide in one look. Nothing here is ticked."
        ));
        let mut picks = Vec::new();
        for (&kind, indices) in &self.selection.rows.stuck {
            let (title, blurb) = stuck_copy(kind, indices, plan);
            let bytes = indices.iter().map(|&index| plan.candidates[index].frees).sum();
            group_prelude(ui, title, &format!("{} · {}", indices.len(), format::bytes(bytes)));
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                muted(ui, blurb);
            });
            rule(ui, theme::BORDER);
            for &index in indices {
                let candidate = &plan.candidates[index];
                let on = self.selection.pick(index) == Pick::Remove;
                ui.push_id(index, |ui| {
                    let clicked =
                        stuck_row(ui, candidate, kind, on, self.problems.get(&index), editable);
                    if clicked {
                        if kind == Stuck::UnsavedWork && !on {
                            self.confirming = (self.confirming != Some(index)).then_some(index);
                        } else {
                            picks.push((index, if on { Pick::Keep } else { Pick::Remove }));
                        }
                    }
                    if self.confirming == Some(index) && !on {
                        let (decision, panel) = unsaved_panel(ui, candidate, editable);
                        if clicked {
                            panel.scroll_to_me(Some(Align::Center));
                        }
                        if let Some(accepted) = decision {
                            self.confirming = None;
                            if accepted {
                                picks.push((index, Pick::Remove));
                            }
                        }
                    }
                });
            }
        }
        self.apply_picks(plan, picks, intents);
        header
    }

    fn show_in_use(&mut self, ui: &mut Ui, tree: &Tree, plan: &Plan, total: u64) -> Response {
        let workspaces = &self.selection.rows.in_use;
        let noun = if workspaces.len() == 1 { "workspace" } else { "workspaces" };
        let detail =
            format!("{} {noun} with a running agent, shell or recent edit", workspaces.len());
        let header = collapsible_heading(
            ui,
            "IN USE NOW",
            &detail,
            total,
            theme::SOFT_RED,
            &mut self.in_use_open,
        );
        if self.in_use_open {
            let drive = crate::winfs::volume_root(tree.root_path());
            for &(node, index) in workspaces {
                let path = tree.path(node);
                let path = path.strip_prefix(&drive).unwrap_or(&path);
                let path =
                    if path.as_os_str().is_empty() { ".".into() } else { path.to_string_lossy() };
                let reason = &plan.candidates[index].reason;
                let reason = reason
                    .strip_prefix("workspace in use by ")
                    .or_else(|| reason.strip_prefix("workspace active: "))
                    .unwrap_or(reason);
                in_use_row(ui, &path, reason, tree.node(node).size);
            }
        }
        header
    }

    fn show_kept(
        &mut self,
        ui: &mut Ui,
        plan: &Plan,
        config: &Config,
        total: u64,
        editable: bool,
        intents: &mut Vec<Intent>,
    ) -> Response {
        let kinds = self.selection.rows.kept.len();
        let noun = if kinds == 1 { "kind" } else { "kinds" };
        let header = collapsible_heading(
            ui,
            "USUALLY KEPT",
            &format!("{kinds} {noun} you rarely remove"),
            total,
            theme::SOFT_TEXT,
            &mut self.kept_open,
        );
        if self.kept_open {
            let mut picks = Vec::new();
            for (&group, indices) in &self.selection.rows.kept {
                let bytes = indices.iter().map(|&index| plan.candidates[index].frees).sum();
                let counts = self.kept_history.get(&group);
                let removed = counts.map_or(0, |counts| counts.removed);
                let offered = counts.map_or(0, |counts| counts.offered);
                let detail = format!(
                    "{} · {} · you removed {removed} of {offered} offered",
                    indices.len(),
                    format::bytes(bytes)
                );
                ui.add_space(9.0);
                split_row(
                    ui,
                    109.0,
                    300.0,
                    8.0,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(8.0);
                            label(ui, RichText::new(kept_title(group, config)).size(15.0).strong());
                            muted(ui, detail);
                        });
                    },
                    |ui| {
                        if ui
                            .add_enabled(editable, standard_button("Stop offering", 32.0))
                            .clicked()
                        {
                            intents.push(Intent::StopOffering(group));
                        }
                    },
                );
                rule(ui, theme::BORDER);
                self.checkbox_rows(ui, plan, indices, editable, &mut picks);
            }
            self.apply_picks(plan, picks, intents);
        }
        header
    }

    fn checkbox_rows(
        &self,
        ui: &mut Ui,
        plan: &Plan,
        indices: &[usize],
        editable: bool,
        picks: &mut Vec<(usize, Pick)>,
    ) {
        for &index in indices {
            let on = self.selection.pick(index) == Pick::Remove;
            if ui.push_id(index, |ui| checkbox_row(ui, &plan.candidates[index], on, editable)).inner
            {
                picks.push((index, if on { Pick::Keep } else { Pick::Remove }));
            }
        }
    }

    fn apply_picks(&mut self, plan: &Plan, picks: Vec<(usize, Pick)>, intents: &mut Vec<Intent>) {
        for (index, pick) in picks {
            if self.selection.set(plan, index, pick) {
                intents.push(Intent::SelectionChanged(index, pick));
            }
        }
    }

    fn show_history(&self, ui: &mut Ui) {
        egui::Frame::new().fill(theme::PANEL).corner_radius(8.0).inner_margin(16.0).show(
            ui,
            |ui| {
                ui.set_width(ui.available_width());
                ui.label(tracked_heading("YOUR LAST CLEAN-UPS", theme::MUTED));
                if self.recent.runs.is_empty() && self.history_error.is_none() {
                    muted(ui, "No clean-ups recorded yet.");
                }
                for run in &self.recent.runs {
                    ui.add_space(4.0);
                    split_row(
                        ui,
                        80.0,
                        125.0,
                        4.0,
                        |ui| {
                            let date = format::local_date(run.started_ms).unwrap_or_default();
                            label(ui, RichText::new(format!("{date} · {}", run.drive)).strong());
                            let noun = if run.items == 1 { "item" } else { "items" };
                            muted(ui, format!("{} {noun}", run.items));
                        },
                        |ui| right_size(ui, run.freed_bytes, theme::SAFE),
                    );
                    if let Some(target) = &run.first_skipped {
                        muted(ui, format!("{} skipped: {}", run.skipped, target.error));
                    }
                    if let Some(target) = &run.first_failed {
                        let name = target
                            .path
                            .file_name()
                            .unwrap_or(target.path.as_os_str())
                            .to_string_lossy();
                        label(
                            ui,
                            RichText::new(format!(
                                "{} failed half-way: {name}, {}.",
                                run.failed,
                                cleanup_problem(&target.path, &target.error).trim_end_matches('.')
                            ))
                            .size(12.0)
                            .color(theme::REVIEW),
                        );
                    }
                    if run.interrupted || run.stopped > 0 {
                        let status = if run.interrupted { "interrupted" } else { "stopped by you" };
                        muted(
                            ui,
                            format!(
                                "{status} after {} of {} folders",
                                run.finished_targets, run.total_targets
                            ),
                        );
                    }
                    ui.add_space(5.0);
                }
                if let Some(error) = &self.history_error {
                    label(
                        ui,
                        RichText::new(format!("Could not read clean-up history: {error}"))
                            .color(theme::SOFT_RED),
                    );
                }
                if let Some(since) = self.recent.since_ms.and_then(format::local_date) {
                    rule(ui, theme::BORDER);
                    muted(
                        ui,
                        format!(
                            "{} freed since {since}.",
                            format::bytes(self.recent.total_freed_bytes)
                        ),
                    );
                }
            },
        );
    }
}

struct ListSizes {
    ready: u64,
    worktrees: u64,
    other_ready: u64,
    stuck: u64,
    in_use: u64,
    kept: u64,
}

impl ListSizes {
    fn new(selection: &Selection, tree: &Tree, plan: &Plan) -> Self {
        let rows = &selection.rows;
        let selected = selection.selected();
        let is_ready = |index: usize| {
            plan.candidates[index].section == Section::Ready || rows.folded[index].is_some()
        };
        let is_worktree_choice =
            |index: usize| rows.folded[index].is_some() || rows.build.contains_key(&index);
        Self {
            ready: plan.frees_together(tree, |index| selected[index] && is_ready(index)),
            worktrees: plan
                .frees_together(tree, |index| selected[index] && is_worktree_choice(index)),
            other_ready: plan.frees_together(tree, |index| {
                selected[index] && is_ready(index) && !is_worktree_choice(index)
            }),
            stuck: plan.frees_together(tree, |index| {
                matches!(plan.candidates[index].section, Section::NeedsLook(_))
            }),
            in_use: rows.in_use.iter().map(|&(node, _)| tree.node(node).size).sum(),
            kept: plan.frees_together(tree, |index| {
                rows.folded[index].is_none()
                    && matches!(plan.candidates[index].section, Section::UsuallyKept(_))
            }),
        }
    }
}

fn volume_bar(ui: &mut Ui, volume: VolumeSpace, selected: u64) {
    let used = volume.total_bytes.saturating_sub(volume.free_bytes);
    let selected = selected.min(used);
    let total = volume.total_bytes.max(1) as f32;
    let (bar, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 10.0), Sense::hover());
    ui.painter().rect_filled(bar, 5.0, theme::BORDER);
    let used_end = bar.left() + bar.width() * (used - selected) as f32 / total;
    let selected_end = bar.left() + bar.width() * used as f32 / total;
    for (start, end, color) in
        [(bar.left(), used_end, theme::USED), (used_end, selected_end, theme::SAFE)]
    {
        if end > start {
            let segment =
                Rect::from_min_max(egui::pos2(start, bar.top()), egui::pos2(end, bar.bottom()));
            ui.painter().rect_filled(segment, 2.0, color);
        }
    }
    response.on_hover_text(format!(
        "{} stays in use · {} this clean-up · {} free now",
        format::bytes(used - selected),
        format::bytes(selected),
        format::bytes(volume.free_bytes)
    ));
}

pub(super) fn centered(ui: &mut Ui, show: impl FnOnce(&mut Ui)) {
    let outer = ui.available_width();
    let width = (outer.min(1400.0) - 48.0).max(0.0);
    let spacing = ui.spacing().item_spacing;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space((outer - width) / 2.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = spacing;
            ui.set_width(width);
            show(ui);
        });
    });
}

fn free_space_arrow(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 14.0), Sense::hover());
    let center = rect.center();
    let tip = center + egui::vec2(6.0, 0.0);
    let stroke = Stroke::new(1.0_f32, theme::MUTED);
    let painter = ui.painter();
    painter.line_segment([center - egui::vec2(6.0, 0.0), tip], stroke);
    painter.line_segment([tip - egui::vec2(4.0, 4.0), tip], stroke);
    painter.line_segment([tip - egui::vec2(4.0, -4.0), tip], stroke);
}

pub(super) fn show_progress(ui: &mut Ui, progress: &CleanProgress) {
    let finished = progress.finished_targets.load(Ordering::Relaxed);
    let total = progress.total_targets.load(Ordering::Relaxed).max(1);
    let bar = egui::ProgressBar::new(finished as f32 / total as f32)
        .text(format!("deleting {finished} of {total}"))
        .fill(theme::SAFE.gamma_multiply(0.6));
    ui.add(bar);
    ui.horizontal(|ui| {
        ui.spinner();
        let entries = progress.removed_entries.load(Ordering::Relaxed);
        ui.label(
            RichText::new(format!("{entries} files and folders removed"))
                .small()
                .color(theme::MUTED),
        );
    });
    let current = progress.current.lock().unwrap().clone();
    ui.add(egui::Label::new(RichText::new(current).small().color(theme::MUTED)).truncate());
    if ui.small_button("stop after this item").clicked() {
        progress.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(super) fn show_report(ui: &mut Ui, report: &CleanReport) {
    egui::Frame::new().fill(theme::RAISED).corner_radius(6.0).inner_margin(10.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let headline = format!("Freed {}", format::bytes(report.freed_bytes()));
        ui.label(RichText::new(headline).size(16.0).strong().color(theme::SAFE));
        let detail = format!(
            "free space {} → {}  ·  {} removed, {} not",
            format::bytes(report.free_bytes_before),
            format::bytes(report.free_bytes_after),
            report.removed_count(),
            report.not_removed().count(),
        );
        ui.label(RichText::new(detail).small().color(theme::MUTED));
        for result in report.not_removed().take(FAILURES_SHOWN) {
            let (label, reason, color) = match &result.outcome {
                Outcome::Skipped(reason) => ("skipped", reason, theme::REVIEW),
                Outcome::Failed(reason) => ("failed", reason, theme::DANGER),
                Outcome::Removed => continue,
            };
            let name = result.path.file_name().unwrap_or_default().to_string_lossy();
            let line = RichText::new(format!("{label}: {name}  ({reason})")).small().color(color);
            ui.add(egui::Label::new(line).truncate())
                .on_hover_text(format!("{}\n{reason}", result.path.display()));
        }
    });
}
