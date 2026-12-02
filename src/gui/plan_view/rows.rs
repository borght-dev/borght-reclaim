use std::borrow::Cow;
use std::path::Path;

use eframe::egui::{
    self, text::LayoutJob, Align, Color32, FontId, Layout, Response, RichText, Sense, Stroke,
    TextFormat, Ui,
};

use super::theme;
use super::Pick;
use crate::format;
use crate::git::{Change, StatusEntry};
use crate::history::CleanProblem;
use crate::plan::{Action, Candidate, Config, KeptGroup, Plan, Proof, Stuck};
use crate::t3;

const ROW_HOVER: Color32 = Color32::from_rgb(0x15, 0x1b, 0x23);

pub(super) fn worktree_row(
    ui: &mut Ui,
    candidate: &Candidate,
    build_bytes: u64,
    current: Pick,
    editable: bool,
) -> Option<Pick> {
    let details = candidate.worktree.as_ref().unwrap();
    let mut picked = None;
    row(ui, egui::Margin::symmetric(8, 10), |ui| {
        let action_width = if build_bytes > 0 { 384.0 } else { 230.0 };
        split_row(
            ui,
            action_width,
            340.0,
            16.0,
            |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal_wrapped(|ui| {
                    label(
                        ui,
                        RichText::new(details.branch.as_deref().unwrap_or("detached HEAD"))
                            .strong(),
                    );
                    match details.proof.as_ref() {
                        Some(Proof::MergedPullRequest(number)) => chip(
                            ui,
                            format!("PR #{number} merged"),
                            theme::MERGED_FILL,
                            theme::MERGED_TEXT,
                        ),
                        Some(Proof::Pushed) => {
                            chip(ui, "pushed", theme::SELECTED_FILL, theme::SOFT_BLUE)
                        }
                        Some(Proof::InBranch(branch)) => chip(
                            ui,
                            format!("commits in {branch}"),
                            theme::RAISED,
                            theme::SOFT_TEXT,
                        ),
                        Some(Proof::OwnBranchOnly) => {
                            chip(ui, "only in its own branch", theme::RAISED, theme::SOFT_TEXT)
                        }
                        None => {}
                    }
                    muted(ui, format!("idle {}", idle(details.idle_seconds)));
                });
                muted(ui, format!("{} · {}", details.repository, details.folder.display()));
                thread_line(ui, details.thread.as_ref());
                let files = &details.ignored_local_files;
                let warning = match files.as_slice() {
                    [] => None,
                    [file] => Some(format!("Loses 1 git-ignored file: {file}")),
                    _ => Some(format!(
                        "Loses {} git-ignored files, e.g. {}",
                        files.len(),
                        files[..2].join(", ")
                    )),
                };
                if let Some(warning) = warning {
                    label(ui, RichText::new(warning).size(12.0).color(theme::REVIEW))
                        .on_hover_text(files.join("\n"));
                }
            },
            |ui| {
                egui::Frame::new()
                    .stroke(Stroke::new(1.0_f32, theme::BORDER))
                    .corner_radius(8.0)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                            let options = [
                                (Pick::Remove, "Whole worktree", candidate.frees, 174.0),
                                (Pick::BuildOutput, "Build output", build_bytes, 154.0),
                                (Pick::Keep, "Keep", 0, 54.0),
                            ];
                            for (pick, title, size, width) in options {
                                if pick == Pick::BuildOutput && size == 0 {
                                    continue;
                                }
                                let (fill, stroke, color) = match (current == pick, pick) {
                                    (true, Pick::Keep) => (
                                        theme::BORDER,
                                        Stroke::new(1.0_f32, theme::MUTED),
                                        theme::TEXT,
                                    ),
                                    (true, _) => (
                                        theme::MERGED_FILL,
                                        Stroke::new(1.0_f32, theme::SAFE),
                                        theme::TEXT,
                                    ),
                                    _ => (Color32::TRANSPARENT, Stroke::NONE, theme::MUTED),
                                };
                                let mut text = LayoutJob::default();
                                text.append(
                                    title,
                                    0.0,
                                    text_format(FontId::proportional(13.0), color),
                                );
                                if pick != Pick::Keep {
                                    text.append(
                                        &format::bytes(size),
                                        6.0,
                                        text_format(FontId::monospace(12.0), color),
                                    );
                                }
                                let button = egui::Button::new(text)
                                    .fill(fill)
                                    .stroke(stroke)
                                    .corner_radius(6.0)
                                    .min_size(egui::vec2(width, 44.0));
                                if ui.add_enabled(editable, button).clicked() {
                                    picked = Some(pick);
                                }
                            }
                        });
                    });
            },
        );
    });
    picked
}

/// The T3 Code thread that worked in this worktree. An open thread may still need it, which is
/// why Reclaim leaves such a worktree unticked.
fn thread_line(ui: &mut Ui, thread: Option<&t3::Thread>) {
    let Some(thread) = thread else { return };
    let (text, color) = if thread.open {
        (format!("T3 thread still open: {}", thread.title), theme::REVIEW)
    } else {
        (format!("Closed T3 thread: {}", thread.title), theme::MUTED)
    };
    label(ui, RichText::new(text).size(12.0).color(color));
}

pub(super) fn checkbox_row(
    ui: &mut Ui,
    candidate: &Candidate,
    mut on: bool,
    editable: bool,
) -> bool {
    row(ui, egui::Margin::symmetric(8, 10), |ui| {
        split_row(
            ui,
            86.0,
            200.0,
            12.0,
            |ui| {
                ui.horizontal_top(|ui| {
                    let check = ui
                        .scope(|ui| {
                            let visuals = &mut ui.style_mut().visuals;
                            visuals.widgets.inactive.fg_stroke.color = theme::SAFE;
                            visuals.widgets.hovered.fg_stroke.color = theme::SAFE;
                            visuals.widgets.active.fg_stroke.color = theme::SAFE;
                            ui.spacing_mut().icon_width = 18.0;
                            ui.add_enabled(editable, egui::Checkbox::without_text(&mut on))
                        })
                        .inner;
                    let text = ui
                        .vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            label(ui, RichText::new(&candidate.title).strong());
                            muted(ui, &candidate.detail);
                        })
                        .response;
                    let text_click = ui.interact(text.rect, check.id.with("label"), Sense::click());
                    check.changed() || (editable && text_click.clicked())
                })
                .inner
            },
            |ui| right_size(ui, candidate.frees, theme::TEXT),
        )
    })
    .inner
}

pub(super) fn stuck_copy(
    kind: Stuck,
    indices: &[usize],
    plan: &Plan,
) -> (&'static str, &'static str) {
    match kind {
        Stuck::HalfRemoved => ("Half-removed checkouts",
            "Tracked files are gone and nothing was edited: a delete that stopped part-way. Finish removing deletes what is left."),
        Stuck::StrayFiles => {
            let multiple = indices.iter().any(|&index| plan.candidates[index].worktree.as_ref().is_some_and(|details| {
                details.status_entries.iter().filter(|entry| entry.change == Change::New && !entry.ignored).count() > 1
            }));
            let title = if multiple { "Held by stray files" } else { "Held by one stray file" };
            (title, "Tracked files are untouched. Untracked files keep each of these. Removing takes those files with it.")
        }
        Stuck::UnsavedWork => ("Unsaved work",
            "Real edits or documents that exist only in this folder. You can still delete them: Reclaim lists every file you would lose and asks once more."),
    }
}

pub(super) fn stuck_row(
    ui: &mut Ui,
    candidate: &Candidate,
    kind: Stuck,
    on: bool,
    problem: Option<&CleanProblem>,
    editable: bool,
) -> bool {
    row(ui, egui::Margin::symmetric(8, 10), |ui| {
        let mut clicked = false;
        split_row(
            ui,
            340.0,
            340.0,
            16.0,
            |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                if let Some(details) = &candidate.worktree {
                    ui.horizontal_wrapped(|ui| {
                        label(
                            ui,
                            RichText::new(details.branch.as_deref().unwrap_or("detached HEAD"))
                                .strong(),
                        );
                        chip(ui, &details.repository, theme::RAISED, theme::SOFT_TEXT);
                        muted(ui, format!("idle {}", idle(details.idle_seconds)));
                    });
                    muted(ui, details.folder.to_string_lossy());
                    thread_line(ui, details.thread.as_ref());
                } else {
                    label(ui, RichText::new(&candidate.title).strong());
                    muted(ui, &candidate.detail);
                }
                label(ui, &candidate.reason);
                if let Some(problem) = problem {
                    let date = format::local_date(problem.at_ms)
                        .unwrap_or_else(|| "an earlier run".to_string());
                    label(
                        ui,
                        RichText::new(format!(
                            "Reclaim stopped here on {date}: {}.",
                            cleanup_problem(&problem.path, &problem.error).trim_end_matches('.')
                        ))
                        .size(12.0)
                        .color(theme::SOFT_BLUE),
                    );
                }
            },
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(mono(format::bytes(candidate.frees), 13.0, theme::TEXT));
                    if !matches!(candidate.action, Action::Unavailable) {
                        let (off, selected) = match kind {
                            Stuck::HalfRemoved => ("Finish removing", "Will finish removing"),
                            Stuck::StrayFiles => ("Remove with these files", "Will remove"),
                            Stuck::UnsavedWork => ("Delete anyway", "Will delete"),
                        };
                        let (fill, border, color) = match (kind, on) {
                            (Stuck::UnsavedWork, true) => {
                                (theme::DESTRUCTIVE_FILL, theme::BLOCKED, theme::TEXT)
                            }
                            (Stuck::UnsavedWork, false) => {
                                (Color32::TRANSPARENT, theme::SOFT_RED, theme::SOFT_RED)
                            }
                            (_, true) => (theme::MERGED_FILL, theme::SAFE, theme::TEXT),
                            (_, false) => (Color32::TRANSPARENT, theme::REVIEW, theme::REVIEW),
                        };
                        let button = styled_button(
                            if on { selected } else { off },
                            44.0,
                            fill,
                            border,
                            color,
                        );
                        clicked = ui.add_enabled(editable, button).clicked();
                    }
                    if let Some(folder) = candidate.occupancy_root.as_deref() {
                        if ui.add(standard_button("Open folder", 44.0)).clicked() {
                            let _ = std::process::Command::new("explorer.exe").arg(folder).spawn();
                        }
                    }
                });
            },
        );
        clicked
    })
    .inner
}

pub(super) fn unsaved_panel(
    ui: &mut Ui,
    candidate: &Candidate,
    editable: bool,
) -> (Option<bool>, Response) {
    let panel = egui::Frame::new().fill(theme::CONFIRM_FILL)
        .stroke(Stroke::new(1.0_f32, theme::BLOCKED)).corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(14, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(details) = &candidate.worktree {
                let branch = details.branch.as_ref().map_or_else(
                    || "Its commits stay.".to_owned(),
                    |branch| format!("The branch {branch} and its commits stay."),
                );
                label(ui, format!("Deleting {} loses these changes and files for good. They exist only in this folder and skip the Recycle Bin. {branch}", details.folder.display()));
                file_list(ui, &details.status_entries);
                muted(ui, "If any of these files changes, or a new one appears, before the clean-up runs, Reclaim skips this worktree.");
            } else {
                label(ui, "No git metadata: Reclaim cannot tell which of its files are unsaved. Everything in this folder goes.");
            }
            ui.horizontal_wrapped(|ui| {
                let delete = egui::Button::new(RichText::new("Delete with these files").strong().color(theme::BACKGROUND))
                    .fill(theme::DANGER).stroke(Stroke::NONE).corner_radius(6.0).min_size(egui::vec2(0.0, 44.0));
                if ui.add_enabled(editable, delete).clicked() { Some(true) }
                else if ui.add(standard_button("Cancel", 44.0)).clicked() { Some(false) }
                else { None }
            }).inner
        });
    (panel.inner, panel.response)
}

pub(in crate::gui) fn file_list(ui: &mut Ui, entries: &[StatusEntry]) {
    let max_height = 230.0;
    let file_text = |entry: &StatusEntry| {
        let change = match entry.change {
            Change::Modified => "modified",
            Change::New => "new",
            Change::Deleted => "deleted",
        };
        let ignored = if entry.ignored { "  (git-ignored)" } else { "" };
        format!("{change}  {}{ignored}", entry.path.display())
    };
    // Edits and new files first; git-ignored files, often thousands, follow them.
    let entries: Vec<&StatusEntry> = entries
        .iter()
        .filter(|entry| !entry.ignored)
        .chain(entries.iter().filter(|entry| entry.ignored))
        .collect();
    let ignored = entries.iter().filter(|entry| entry.ignored).count();
    if ignored > 0 {
        muted(
            ui,
            format!(
                "{} changed or new, then {} git-ignored files:",
                format::count((entries.len() - ignored) as u64),
                format::count(ignored as u64)
            ),
        );
    }
    ui.scope(|ui| {
        ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
        ui.spacing_mut().item_spacing.y = 2.0;
        // Half-removed worktrees can contain tens of thousands of missing paths.
        let large = entries.len() > 200;
        let area = if large { egui::ScrollArea::both() } else { egui::ScrollArea::vertical() };
        let area = area.id_salt("file-list").max_height(max_height).min_scrolled_height(max_height);
        if large {
            area.show_rows(ui, 16.0, entries.len(), |ui, visible| {
                for entry in &entries[visible] {
                    ui.add(
                        egui::Label::new(mono(file_text(entry), 12.0, theme::TEXT))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });
        } else {
            area.show(ui, |ui| {
                for entry in &entries {
                    label(ui, mono(file_text(entry), 12.0, theme::TEXT));
                }
            });
        }
    });
}

pub(super) fn kept_title(group: KeptGroup, config: &Config) -> String {
    match group {
        KeptGroup::YoungDependencies => {
            format!("Dependencies installed in the last {} days", config.dependencies_idle_days)
        }
        KeptGroup::GlobalCliPackages => "Global CLI packages".into(),
        KeptGroup::LargeFiles => "Large files".into(),
        KeptGroup::StaleFolders => {
            format!("Folders untouched for {}+ days", config.stale_folder_days)
        }
        KeptGroup::NpmDownloadCache => "npm download cache".into(),
        KeptGroup::UnprovenBuildOutput => "Build output git cannot vouch for".into(),
    }
}

pub(super) fn in_use_row(ui: &mut Ui, path: &str, reason: &str, size: u64) {
    row(ui, egui::Margin { left: 30, right: 8, top: 10, bottom: 10 }, |ui| {
        split_row(
            ui,
            86.0,
            230.0,
            16.0,
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    label(ui, path);
                    muted(ui, reason);
                });
            },
            |ui| right_size(ui, size, theme::TEXT),
        );
    });
}

pub(super) fn split_row<R>(
    ui: &mut Ui,
    right_width: f32,
    min_left: f32,
    gap: f32,
    left: impl FnOnce(&mut Ui) -> R,
    right: impl FnOnce(&mut Ui),
) -> R {
    let width = ui.available_width();
    if width >= min_left + gap + right_width {
        let spacing = ui.spacing().item_spacing;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let result = ui
                .vertical(|ui| {
                    ui.spacing_mut().item_spacing = spacing;
                    ui.set_width(width - gap - right_width);
                    left(ui)
                })
                .inner;
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = spacing;
                ui.set_width(right_width);
                right(ui);
            });
            result
        })
        .inner
    } else {
        let result = left(ui);
        right(ui);
        result
    }
}

fn row<R>(
    ui: &mut Ui,
    margin: egui::Margin,
    show: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<R> {
    let background = ui.painter().add(egui::Shape::Noop);
    let row = egui::Frame::new().inner_margin(margin).show(ui, |ui| {
        ui.set_width(ui.available_width());
        show(ui)
    });
    if row.response.contains_pointer() {
        ui.painter().set(background, egui::Shape::rect_filled(row.response.rect, 0.0, ROW_HOVER));
    }
    ui.painter().hline(
        row.response.rect.x_range(),
        row.response.rect.bottom(),
        Stroke::new(1.0_f32, theme::RAISED),
    );
    row
}

pub(super) fn group_prelude(ui: &mut Ui, title: &str, detail: &str) {
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(8.0);
        label(ui, RichText::new(title).size(15.0).strong());
        muted(ui, detail);
    });
}

pub(super) fn group_heading(ui: &mut Ui, title: &str, detail: &str, size: u64) {
    split_row(
        ui,
        86.0,
        400.0,
        6.0,
        |ui| group_prelude(ui, title, detail),
        |ui| {
            ui.add_space(8.0);
            right_size(ui, size, theme::MUTED);
        },
    );
    rule(ui, theme::BORDER);
}

pub(super) fn collapsible_heading(
    ui: &mut Ui,
    title: &str,
    detail: &str,
    total: u64,
    color: Color32,
    open: &mut bool,
) -> Response {
    let header = egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        split_row(
            ui,
            86.0,
            310.0,
            10.0,
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
                    let center = rect.center();
                    let points = if *open {
                        [egui::vec2(-4.0, -2.0), egui::vec2(0.0, 2.0), egui::vec2(4.0, -2.0)]
                    } else {
                        [egui::vec2(-2.0, -4.0), egui::vec2(2.0, 0.0), egui::vec2(-2.0, 4.0)]
                    };
                    let [start, middle, end] = points.map(|point| center + point);
                    let stroke = Stroke::new(1.5_f32, theme::MUTED);
                    ui.painter().line_segment([start, middle], stroke);
                    ui.painter().line_segment([middle, end], stroke);
                    let dot = if color == theme::SOFT_TEXT { theme::FAINT } else { theme::BLOCKED };
                    section_dot(ui, dot);
                    ui.label(tracked_heading(title, color));
                    label(ui, RichText::new(detail).size(13.0).color(theme::MUTED));
                });
            },
            |ui| right_size(ui, total, theme::TEXT),
        );
    });
    let response = ui.interact(header.response.rect, ui.make_persistent_id(title), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title));
    if response.clicked() {
        *open = !*open;
    }
    rule(ui, theme::BORDER);
    response
}

pub(super) fn section_name(ui: &mut Ui, name: &str, color: Color32) {
    section_dot(ui, color);
    ui.label(tracked_heading(name, color));
}

fn section_dot(ui: &mut Ui, color: Color32) {
    let (dot, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), Sense::hover());
    ui.painter().circle_filled(dot.center(), 4.5, color);
}

pub(super) fn tracked_heading(name: &str, color: Color32) -> LayoutJob {
    let mut text = LayoutJob::default();
    text.append(name, 0.0, heading_format(color));
    text
}

fn heading_format(color: Color32) -> TextFormat {
    TextFormat { extra_letter_spacing: 0.65, ..text_format(FontId::proportional(13.0), color) }
}

fn text_format(font_id: FontId, color: Color32) -> TextFormat {
    TextFormat { font_id, color, ..Default::default() }
}

pub(in crate::gui) fn rule(ui: &mut Ui, color: Color32) {
    let (line, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().hline(line.x_range(), line.center().y, Stroke::new(1.0_f32, color));
}

pub(super) fn cleanup_problem<'a>(folder: &Path, error: &'a str) -> Cow<'a, str> {
    let Some((path, outcome)) =
        error.strip_prefix("worktree contents remain: ").and_then(|detail| detail.split_once(": "))
    else {
        return Cow::Borrowed(error);
    };
    let Ok(relative) = Path::new(path).strip_prefix(folder) else {
        return Cow::Borrowed(error);
    };
    let reason = outcome
        .strip_prefix("Skipped(\"")
        .or_else(|| outcome.strip_prefix("Failed(\""))
        .and_then(|message| message.strip_suffix("\")"))
        .unwrap_or(outcome);
    let reason = if reason.contains("(os error 5)") { "Access denied" } else { reason };
    Cow::Owned(format!("{reason} on {}", relative.display()))
}

pub(super) fn right_size(ui: &mut Ui, size: u64, color: Color32) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.label(mono(format::bytes(size), 13.0, color));
    });
}

fn chip(ui: &mut Ui, text: impl Into<RichText>, fill: Color32, color: Color32) {
    egui::Frame::new()
        .fill(fill)
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| label(ui, text.into().size(12.0).color(color)));
}

pub(super) fn mono(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text).monospace().size(size).color(color)
}

pub(super) fn muted(ui: &mut Ui, text: impl Into<RichText>) {
    label(ui, text.into().size(12.0).color(theme::MUTED));
}

pub(super) fn prose(ui: &mut Ui, text: impl Into<RichText>) {
    ui.vertical(|ui| {
        ui.set_max_width(ui.available_width().min(780.0));
        label(ui, text.into().size(13.0).color(theme::MUTED));
    });
}

pub(super) fn label(ui: &mut Ui, text: impl Into<egui::WidgetText>) -> Response {
    ui.add(egui::Label::new(text).wrap())
}

pub(in crate::gui) fn standard_button(text: &str, height: f32) -> egui::Button<'_> {
    styled_button(text, height, theme::RAISED, theme::BORDER, theme::TEXT)
}

fn styled_button(
    text: &str,
    height: f32,
    fill: Color32,
    stroke: Color32,
    text_color: Color32,
) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, stroke))
        .corner_radius(6.0)
        .min_size(egui::vec2(0.0, height))
}

fn idle(seconds: i64) -> String {
    let age = format::age(seconds);
    let unit = age.find(|character: char| character.is_ascii_alphabetic());
    match unit {
        Some(index) if index > 0 => format!("{} {}", &age[..index], &age[index..]),
        _ => age,
    }
}
