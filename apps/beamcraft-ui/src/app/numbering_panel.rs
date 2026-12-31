// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! The Numbering bench (#846): preview part and assembly marks, inspect their approval state
//! and apply the reviewed proposal to the model.

use super::App;
use crate::camera::View;
use crate::command;
use crate::tools::ToolError;
use beamcraft_commands::worker::{self, NumberingApproval, NumberingPreview};
use beamcraft_engine::ViewSnapshot;
use beamcraft_engine::numbering::{GroupKind, Series, Settings, Status};
use beamcraft_host::control::Cancellation;
use beamcraft_model::id::ElementId;
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// Which rows are displayed in the Numbering preview table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PreviewFilter {
    /// Both part and assembly groups.
    #[default]
    All,
    /// Only part groups (plates, beams, columns).
    Parts,
    /// Only assembly groups.
    Assemblies,
}

/// State of the Numbering bench between frames.
pub(crate) struct Panel {
    /// Plate numbering series prefix and start number.
    pub(crate) plate_prefix: String,
    pub(crate) plate_start: String,
    /// Beam numbering series prefix and start number.
    pub(crate) beam_prefix: String,
    pub(crate) beam_start: String,
    /// Column numbering series prefix and start number.
    pub(crate) column_prefix: String,
    pub(crate) column_start: String,
    /// Assembly numbering series prefix and start number.
    pub(crate) assembly_prefix: String,
    pub(crate) assembly_start: String,
    /// Comparison tolerance in mm.
    pub(crate) tolerance: String,
    /// Whether to compare part names.
    pub(crate) compare_name: bool,
    /// Whether to compare holes.
    pub(crate) compare_holes: bool,
    /// Whether the interactive preview table window is open.
    pub(crate) preview_open: bool,
    /// Which group kinds the preview table currently displays.
    pub(crate) preview_filter: PreviewFilter,
    /// Row currently highlighted in the preview table.
    pub(crate) selected_group: Option<usize>,
    /// Latest preview report.
    pub(crate) report: Option<NumberingPreview>,
    /// Settings that produced `report` (used to disable Apply when settings change).
    pub(crate) preview_settings: Option<Settings>,
    /// Model revision that was on screen when `report` was generated.
    pub(crate) preview_revision: Option<String>,
    /// Settings carried by the in-flight preview job.
    pending_preview_settings: Option<Settings>,
    /// Revision carried by the in-flight preview job.
    pending_preview_revision: Option<String>,
    pub(super) preview_job: Option<Receiver<Result<NumberingPreview, ToolError>>>,
    pub(super) approve_job: Option<Receiver<Result<String, ToolError>>>,
    /// Last outcome or refusal message.
    pub(crate) note: Option<Result<String, String>>,
}

impl Panel {
    pub(super) fn empty() -> Self {
        Self {
            plate_prefix: "PL".into(),
            plate_start: "1".into(),
            beam_prefix: "B".into(),
            beam_start: "1".into(),
            column_prefix: "C".into(),
            column_start: "1".into(),
            assembly_prefix: "A".into(),
            assembly_start: "1".into(),
            tolerance: "0.1".into(),
            compare_name: false,
            compare_holes: true,
            preview_open: false,
            preview_filter: PreviewFilter::All,
            selected_group: None,
            report: None,
            preview_settings: None,
            preview_revision: None,
            pending_preview_settings: None,
            pending_preview_revision: None,
            preview_job: None,
            approve_job: None,
            note: None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.preview_job.is_some() || self.approve_job.is_some()
    }

    fn settings(&self) -> Result<Settings, String> {
        let series = |label: &str, prefix: &str, start: &str| {
            let start = start
                .trim()
                .parse()
                .map_err(|_| format!("{label} series needs a numeric start."))?;
            Ok::<_, String>(Series {
                prefix: prefix.trim().to_owned(),
                start,
            })
        };
        let tolerance = self.tolerance.trim();
        let tolerance_mm = if tolerance.is_empty() {
            Settings::default().tolerance_mm
        } else {
            tolerance
                .parse::<f64>()
                .map_err(|_| format!("Tolerance \"{tolerance}\" is not a valid number."))?
        };
        if !tolerance_mm.is_finite() || tolerance_mm < 0.0 {
            return Err("Enter a non-negative tolerance in millimetres.".into());
        }
        Ok(Settings {
            plate: series("Plate", &self.plate_prefix, &self.plate_start)?,
            beam: series("Beam", &self.beam_prefix, &self.beam_start)?,
            column: series("Column", &self.column_prefix, &self.column_start)?,
            assembly: series("Assembly", &self.assembly_prefix, &self.assembly_start)?,
            tolerance_mm,
            compare_name: self.compare_name,
            compare_holes: self.compare_holes,
        })
    }
}

impl App {
    /// Opens the unified Numbering popup window without disturbing the right-side Properties panel.
    pub(crate) fn open_numbering_window(&mut self) {
        self.numbering.preview_open = true;
    }

    /// Reads the current proposal on a background worker and opens the preview table.
    pub(crate) fn numbering_preview(&mut self) {
        if self.source.read_only() || self.numbering.busy() {
            return;
        }
        let settings = match self.numbering.settings() {
            Ok(settings) => settings,
            Err(message) => {
                self.numbering.note = Some(Err(message));
                return;
            }
        };
        let settings_for_job = settings.clone();
        let revision_for_job = self.revision_on_screen();
        let store = self.source.store.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-numbering-preview".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    Ok(worker::preview_numbering_at(
                        &worker, store, settings, &control,
                    )?)
                })();
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.numbering.pending_preview_settings = Some(settings_for_job);
                self.numbering.pending_preview_revision = revision_for_job;
                self.numbering.preview_job = Some(rx);
                self.numbering.note = None;
            }
            Err(_) => {
                self.numbering.note =
                    Some(Err("The numbering preview could not be started.".into()));
            }
        }
    }

    /// Applies the reviewed proposal on a background worker.
    pub(crate) fn numbering_approve(&mut self) {
        if self.source.read_only() {
            return;
        }
        if self.other_command_running() || self.numbering.busy() {
            self.numbering.note = Some(Err("Another command is running; wait for it.".into()));
            return;
        }
        let Some(report) = &self.numbering.report else {
            self.numbering.note = Some(Err("Generate a preview before applying numbering.".into()));
            return;
        };
        let settings = match self.numbering.settings() {
            Ok(settings) => settings,
            Err(message) => {
                self.numbering.note = Some(Err(message));
                return;
            }
        };
        let request = NumberingApproval {
            store: self.source.store.clone(),
            actor: self.source.actor.clone(),
            settings,
            preview_token: report.preview_token,
        };
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-numbering-approve".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let counts = worker::approve_numbering_at(&worker, request, &control)?;
                    let marks = counts.marks.unwrap_or_default();
                    let groups = counts.groups.unwrap_or_default();
                    Ok(format!(
                        "Numbering applied: {marks} mark(s) across {groups} group(s)."
                    ))
                })();
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.numbering.approve_job = Some(rx);
                self.numbering.note = None;
            }
            Err(_) => {
                self.numbering.note =
                    Some(Err("The numbering approval could not be started.".into()));
            }
        }
    }

    /// Highlights all parts belonging to preview group `index` in the 3D viewport.
    fn select_numbering_group(&mut self, index: usize) {
        let Some(group) = self
            .numbering
            .report
            .as_ref()
            .and_then(|r| r.groups.get(index))
            .cloned()
        else {
            return;
        };
        self.numbering.selected_group = Some(index);
        self.drop_grid_edit();

        let mut highlight_ids: Vec<String> = Vec::new();
        if group.kind == GroupKind::Assembly {
            for asm_id in &group.members {
                let asm_id = asm_id.to_string();
                if let Some(row) = self.assembly.list.iter().find(|a| a.id == asm_id) {
                    if let Some(main) = &row.main
                        && !highlight_ids.contains(main)
                    {
                        highlight_ids.push(main.clone());
                    }
                    for part in &row.parts {
                        if !highlight_ids.contains(part) {
                            highlight_ids.push(part.clone());
                        }
                    }
                }
            }
        } else {
            highlight_ids = group.members.iter().map(ToString::to_string).collect();
        }
        self.reset_part_properties();
        self.selected_many = highlight_ids.clone();
        if let Some(primary) = highlight_ids.first().cloned() {
            self.editor.select_id(primary);
            self.refresh_selection();
        }
    }

    /// Polls background preview and approval jobs for the Numbering bench.
    pub(crate) fn poll_numbering(&mut self) {
        if let Some(rx) = &self.numbering.preview_job {
            match rx.try_recv() {
                Ok(Ok(report)) => {
                    self.numbering.preview_job = None;
                    let summary = format!(
                        "Preview ready: {} group(s) · status: {}.",
                        report.groups.len(),
                        report.state.as_str()
                    );
                    self.numbering.selected_group = None;
                    self.numbering.report = Some(report);
                    self.numbering.preview_settings =
                        self.numbering.pending_preview_settings.take();
                    self.numbering.preview_revision =
                        self.numbering.pending_preview_revision.take();
                    self.numbering.preview_open = true;
                    self.numbering.note = Some(Ok(summary));
                }
                Ok(Err(err)) => {
                    self.numbering.preview_job = None;
                    self.numbering.pending_preview_settings = None;
                    self.numbering.pending_preview_revision = None;
                    self.numbering.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.numbering.preview_job = None;
                    self.numbering.pending_preview_settings = None;
                    self.numbering.pending_preview_revision = None;
                }
            }
        }
        let Some(rx) = &self.numbering.approve_job else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(res) => res,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(ToolError::local(
                "OUTCOME_UNKNOWN",
                "The numbering approval ended without a result.",
            )),
        };
        self.numbering.approve_job = None;
        match result {
            Ok(msg) => {
                self.numbering.note = Some(Ok(msg));
                self.numbering_preview();
                self.assembly_load();
                self.reload();
            }
            Err(error) => {
                if error.code == "OUTCOME_UNKNOWN" {
                    self.numbering_preview();
                    self.assembly_load();
                    self.reload();
                }
                self.numbering.note = Some(Err(error.to_string()));
            }
        }
    }

    /// Bottom action bar for `Bench::Numbering`.
    pub(crate) fn numbering_actions(&mut self, ui: &mut egui::Ui) {
        let busy = self.numbering.busy() || self.other_command_running();
        let done = crate::kit::actions(ui, "Generate preview", !busy, "Cancel", busy);
        if done.primary {
            self.numbering_preview();
        }
        if done.cancel {
            self.set_bench(super::workbench::Bench::Select);
        }
    }

    /// Renders the Numbering inspector panel.
    pub(crate) fn numbering_panel(&mut self, ui: &mut egui::Ui) {
        use crate::kit;
        use crate::theme::{self, Icon, Kind, Palette};
        let palette = Palette::current(ui);
        ui.set_max_width(ui.available_width());
        kit::type_header(ui, Icon::Numbering, "Numbering", |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(
                    ui,
                    Icon::Refresh,
                    "Generate preview",
                    !self.numbering.busy() && !self.other_command_running(),
                )
                .clicked()
                {
                    self.numbering_preview();
                }
            });
        });

        kit::section(ui, "num", "Comparison rules", true, |ui| {
            kit::prop_row(ui, "Compare holes", |ui| {
                ui.checkbox(&mut self.numbering.compare_holes, "Separate by holes");
            });
            kit::prop_row(ui, "Compare name", |ui| {
                ui.checkbox(&mut self.numbering.compare_name, "Separate by part name");
            });
            super::field(ui, "Tolerance, mm", &mut self.numbering.tolerance);
        });

        kit::section(ui, "num", "Numbering series", true, |ui| {
            let mut series_row = |label: &str, prefix: &mut String, start: &mut String| {
                kit::prop_row(ui, label, |ui| {
                    ui.horizontal(|ui| {
                        let prefix_width = ui.available_width() * 0.5;
                        ui.add(
                            egui::TextEdit::singleline(prefix)
                                .desired_width(prefix_width)
                                .hint_text("Prefix"),
                        );
                        ui.label(egui::RichText::new(":").color(palette.muted));
                        ui.add(
                            egui::TextEdit::singleline(start)
                                .desired_width(f32::INFINITY)
                                .hint_text("1"),
                        );
                    });
                });
            };
            series_row(
                "Plate",
                &mut self.numbering.plate_prefix,
                &mut self.numbering.plate_start,
            );
            series_row(
                "Beam",
                &mut self.numbering.beam_prefix,
                &mut self.numbering.beam_start,
            );
            series_row(
                "Column",
                &mut self.numbering.column_prefix,
                &mut self.numbering.column_start,
            );
            series_row(
                "Assembly",
                &mut self.numbering.assembly_prefix,
                &mut self.numbering.assembly_start,
            );
        });

        kit::section(ui, "num", "Display in 3D", true, |ui| {
            kit::prop_row(ui, "Part marks", |ui| {
                ui.checkbox(&mut self.show_marks, "Show marks in 3D view");
            });
            let count = self.grid_scene.part_marks.len().to_string();
            kit::prop_info(ui, "Stored marks", Some(&count), "0");
        });

        if let Some(report) = &self.numbering.report {
            kit::section(ui, "num", "Last preview", true, |ui| {
                kit::prop_info(ui, "Status", Some(report.state.as_str()), "—");
                let counts = format!(
                    "{} group(s) · {} marked · {} unmarked · {} differing",
                    report.groups.len(),
                    report.marked,
                    report.unmarked,
                    report.differing
                );
                kit::prop_info(ui, "Summary", Some(&counts), "—");
                kit::prop_row(ui, "", |ui| {
                    if theme::button(
                        ui,
                        Kind::Secondary,
                        "Open preview table",
                        !self.numbering.preview_open,
                    )
                    .clicked()
                    {
                        self.numbering.preview_open = true;
                    }
                });
            });
        }
    }

    /// Unified floating Numbering window: settings, Generate preview, interactive preview
    /// table (click any row to highlight in 3D) and guarded Apply numbering button.
    pub(crate) fn numbering_preview_window(&mut self, ctx: &egui::Context) {
        if !self.numbering.preview_open {
            return;
        }
        let mut open = self.numbering.preview_open;
        let mut clicked_row: Option<usize> = None;
        let mut run_preview = false;
        let mut apply = false;
        let mut close = false;
        let busy = self.numbering.busy() || self.other_command_running();
        let current_rev = self.revision_on_screen();
        let stored_marks_count = self.grid_scene.part_marks.len();

        crate::kit::tool_window("Numbering", &mut open, ctx)
            .resizable(true)
            .default_width(860.0)
            .default_height(500.0)
            .show(ctx, |ui| {
                let palette = crate::theme::Palette::current(ui);
                let current_settings = self.numbering.settings();
                let settings_valid = current_settings.is_ok();
                let has_report = self.numbering.report.is_some();
                let has_groups = self
                    .numbering
                    .report
                    .as_ref()
                    .is_some_and(|r| !r.groups.is_empty());
                let has_overlap = self.numbering.report.as_ref().is_some_and(|r| {
                    r.groups.iter().any(|g| g.status == Status::Overlapping)
                });
                let settings_match = match (&current_settings, &self.numbering.preview_settings) {
                    (Ok(cur), Some(prev)) => cur == prev,
                    _ => false,
                };
                let revision_match = self.numbering.preview_revision == current_rev;
                let preview_fresh = has_report && settings_match && revision_match;
                let can_apply = preview_fresh && has_groups && !has_overlap && !busy;

                let apply_disabled_reason = if busy {
                    "Wait for the current operation to finish."
                } else if !has_report {
                    "Click Generate preview first."
                } else if !settings_valid {
                    "Fix invalid numbering settings first."
                } else if !settings_match {
                    "Settings changed — click Generate preview to update the proposal."
                } else if !revision_match {
                    "Model changed — click Generate preview to update the proposal."
                } else if !has_groups {
                    "No parts or assemblies to number."
                } else if has_overlap {
                    "Overlapping series detected — adjust prefixes or start numbers and preview again."
                } else {
                    ""
                };

                // Bottom action bar (always fits cleanly with Generate preview, Apply numbering, Close).
                egui::Panel::bottom("numbering-preview-actions")
                    .frame(
                        egui::Frame::new()
                            .fill(palette.surface)
                            .inner_margin(egui::Margin::symmetric(0, 6)),
                    )
                    .show(ui, |ui| {
                        ui.separator();
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if let Some(note) = &self.numbering.note {
                                match note {
                                    Ok(msg) => {
                                        ui.label(
                                            egui::RichText::new(msg)
                                                .size(11.0)
                                                .color(palette.muted),
                                        );
                                    }
                                    Err(msg) => {
                                        ui.label(
                                            egui::RichText::new(msg)
                                                .size(11.0)
                                                .color(palette.error),
                                        );
                                    }
                                }
                            } else if !apply_disabled_reason.is_empty() && !busy {
                                ui.label(
                                    egui::RichText::new(apply_disabled_reason)
                                        .size(11.0)
                                        .color(palette.muted),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if crate::theme::button(
                                        ui,
                                        crate::theme::Kind::Secondary,
                                        "Close",
                                        true,
                                    )
                                    .clicked()
                                    {
                                        close = true;
                                    }
                                    let apply_btn = crate::theme::button(
                                        ui,
                                        if can_apply {
                                            crate::theme::Kind::Primary
                                        } else {
                                            crate::theme::Kind::Secondary
                                        },
                                        "Apply numbering",
                                        can_apply,
                                    )
                                    .on_disabled_hover_text(apply_disabled_reason);
                                    if apply_btn.clicked() {
                                        apply = true;
                                    }
                                    let preview_btn = crate::theme::button(
                                        ui,
                                        if !preview_fresh {
                                            crate::theme::Kind::Primary
                                        } else {
                                            crate::theme::Kind::Secondary
                                        },
                                        if preview_fresh {
                                            "Refresh preview"
                                        } else {
                                            "Generate preview"
                                        },
                                        !busy && settings_valid && !self.source.read_only(),
                                    );
                                    if preview_btn.clicked() {
                                        run_preview = true;
                                    }
                                },
                            );
                        });
                    });

                // Left column: all Numbering settings inside the popup window (no right Property panel needed).
                egui::Panel::left("numbering-window-settings")
                    .default_size(245.0)
                    .min_size(210.0)
                    .max_size(320.0)
                    .resizable(true)
                    .frame(
                        egui::Frame::new()
                            .fill(palette.surface)
                            .inner_margin(egui::Margin {
                                left: 0,
                                right: 10,
                                top: 2,
                                bottom: 2,
                            }),
                    )
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("numbering-settings-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("NUMBERING SERIES")
                                        .size(10.5)
                                        .strong()
                                        .color(palette.muted),
                                );
                                ui.add_space(4.0);
                                egui::Grid::new("numbering-win-series")
                                    .num_columns(3)
                                    .spacing([6.0, 6.0])
                                    .show(ui, |ui| {
                                        let mut row = |label: &str, prefix: &mut String, start: &mut String| {
                                            ui.label(
                                                egui::RichText::new(label)
                                                    .size(11.5)
                                                    .color(palette.muted),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(prefix)
                                                    .desired_width(64.0)
                                                    .hint_text("Prefix"),
                                            );
                                            ui.add(
                                                egui::TextEdit::singleline(start)
                                                    .desired_width(52.0)
                                                    .hint_text("1"),
                                            );
                                            ui.end_row();
                                        };
                                        row(
                                            "Plate",
                                            &mut self.numbering.plate_prefix,
                                            &mut self.numbering.plate_start,
                                        );
                                        row(
                                            "Beam",
                                            &mut self.numbering.beam_prefix,
                                            &mut self.numbering.beam_start,
                                        );
                                        row(
                                            "Column",
                                            &mut self.numbering.column_prefix,
                                            &mut self.numbering.column_start,
                                        );
                                        row(
                                            "Assembly",
                                            &mut self.numbering.assembly_prefix,
                                            &mut self.numbering.assembly_start,
                                        );
                                    });

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("COMPARISON RULES")
                                        .size(10.5)
                                        .strong()
                                        .color(palette.muted),
                                );
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut self.numbering.compare_holes,
                                    "Separate by holes",
                                );
                                ui.checkbox(
                                    &mut self.numbering.compare_name,
                                    "Separate by part name",
                                );
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("Tolerance (mm):")
                                            .size(11.5)
                                            .color(palette.muted),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.numbering.tolerance)
                                            .desired_width(64.0),
                                    );
                                });
                                if let Err(msg) = &current_settings {
                                    ui.add_space(4.0);
                                    ui.colored_label(palette.error, msg);
                                }

                                ui.add_space(10.0);
                                ui.separator();
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("DISPLAY IN 3D")
                                        .size(10.5)
                                        .strong()
                                        .color(palette.muted),
                                );
                                ui.add_space(4.0);
                                ui.checkbox(&mut self.show_marks, "Show marks in 3D");
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Stored marks: {stored_marks_count}"
                                    ))
                                    .size(11.0)
                                    .color(palette.muted),
                                );
                            });
                    });

                // Right area: preview summary, filter tabs and group table.
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(palette.surface)
                            .inner_margin(egui::Margin {
                                left: 10,
                                right: 0,
                                top: 2,
                                bottom: 2,
                            }),
                    )
                    .show(ui, |ui| {
                        let Some(report) = self.numbering.report.as_ref() else {
                            ui.add_space(24.0);
                            ui.vertical_centered(|ui| {
                                if busy {
                                    ui.spinner();
                                    ui.add_space(6.0);
                                    ui.label("Computing numbering preview…");
                                } else {
                                    ui.label(
                                        egui::RichText::new("No preview generated yet.")
                                            .size(13.0)
                                            .strong(),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "Configure series and rules on the left, then click Generate preview.",
                                        )
                                        .size(11.5)
                                        .color(palette.muted),
                                    );
                                }
                            });
                            return;
                        };

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Status: {}  ·  {} group(s)  ·  {} marked  ·  {} unmarked  ·  {} differing",
                                    report.state.as_str(),
                                    report.groups.len(),
                                    report.marked,
                                    report.unmarked,
                                    report.differing
                                ))
                                .size(11.5)
                                .color(palette.text),
                            );
                        });
                        if !preview_fresh {
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(format!("⚠ {apply_disabled_reason}"))
                                    .size(11.0)
                                    .color(crate::theme::BRAND),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            for (filter, label) in [
                                (PreviewFilter::All, "All"),
                                (PreviewFilter::Parts, "Parts"),
                                (PreviewFilter::Assemblies, "Assemblies"),
                            ] {
                                ui.selectable_value(&mut self.numbering.preview_filter, filter, label);
                            }
                            if busy {
                                ui.separator();
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new("Running…")
                                        .size(11.0)
                                        .color(palette.muted),
                                );
                            }
                        });
                        ui.add_space(4.0);
                        ui.separator();

                        let filter = self.numbering.preview_filter;
                        egui::ScrollArea::both()
                            .id_salt("numbering-preview-table-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                egui::Grid::new("numbering-preview-table")
                                    .num_columns(6)
                                    .striped(true)
                                    .spacing([12.0, 5.0])
                                    .show(ui, |ui| {
                                        for h in [
                                            "Position", "Kind", "Qty", "Proposal", "Stored",
                                            "Details",
                                        ] {
                                            ui.label(
                                                egui::RichText::new(h)
                                                    .size(11.0)
                                                    .strong()
                                                    .color(palette.muted),
                                            );
                                        }
                                        ui.end_row();

                                        for (idx, g) in report.groups.iter().enumerate() {
                                            let visible = match filter {
                                                PreviewFilter::All => true,
                                                PreviewFilter::Parts => {
                                                    g.kind != GroupKind::Assembly
                                                }
                                                PreviewFilter::Assemblies => {
                                                    g.kind == GroupKind::Assembly
                                                }
                                            };
                                            if !visible {
                                                continue;
                                            }
                                            let selected = self.numbering.selected_group == Some(idx);
                                            let pos_resp = ui.selectable_label(
                                                selected,
                                                egui::RichText::new(&g.position).strong(),
                                            );
                                            let kind_resp =
                                                ui.selectable_label(selected, g.kind.as_str());
                                            let qty_resp =
                                                ui.selectable_label(selected, g.count.to_string());
                                            let status_color = if g.status == Status::Overlapping {
                                                palette.error
                                            } else {
                                                palette.text
                                            };
                                            let status_resp = ui.selectable_label(
                                                selected,
                                                egui::RichText::new(g.status.as_str())
                                                    .color(status_color),
                                            );
                                            let stored_resp =
                                                ui.selectable_label(selected, g.stored.as_str());
                                            let desc_resp =
                                                ui.selectable_label(selected, &g.description);
                                            ui.end_row();
                                            if pos_resp.clicked()
                                                || kind_resp.clicked()
                                                || qty_resp.clicked()
                                                || status_resp.clicked()
                                                || stored_resp.clicked()
                                                || desc_resp.clicked()
                                            {
                                                clicked_row = Some(idx);
                                            }
                                        }
                                    });
                            });
                    });
            });

        self.numbering.preview_open = open && !close;
        if let Some(idx) = clicked_row {
            self.select_numbering_group(idx);
        }
        if run_preview {
            self.numbering_preview();
        }
        if apply {
            self.numbering_approve();
        }
    }
}

/// Paints approved part and assembly marks as screen-space tags on the 3D viewport (#846).
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_marks_3d(
    ui: &egui::Ui,
    rect: egui::Rect,
    view: &View,
    origin: [f64; 3],
    snapshot: &ViewSnapshot,
    marks: &BTreeMap<ElementId, String>,
    assembly_of_part: &BTreeMap<ElementId, String>,
    keep: &dyn Fn(&ElementId) -> bool,
) {
    if marks.is_empty() {
        return;
    }
    let palette = crate::theme::Palette::current(ui);
    let painter = ui.painter_at(rect);
    let bg = palette.surface.gamma_multiply(0.90);
    let stroke = egui::Stroke::new(1.0, crate::theme::BRAND.gamma_multiply(0.8));
    let mut claimed: Vec<egui::Rect> = Vec::new();
    let max_labels = 256usize;
    let mut drawn = 0usize;

    for element in snapshot.elements() {
        if drawn >= max_labels {
            break;
        }
        if !keep(&element.id) {
            continue;
        }
        let part_mark = marks.get(&element.id);
        let asm_mark = assembly_of_part.get(&element.id);
        let label = match (asm_mark, part_mark) {
            (Some(a), Some(p)) => format!("{a} / {p}"),
            (None, Some(p)) => p.clone(),
            (Some(a), None) => a.clone(),
            (None, None) => continue,
        };
        let bounds = element.full.world_bounds;
        let center = [
            0.5 * (bounds.min[0] + bounds.max[0]),
            0.5 * (bounds.min[1] + bounds.max[1]),
            0.5 * (bounds.min[2] + bounds.max[2]),
        ];
        let local = [
            (center[0] - origin[0]) as f32,
            (center[1] - origin[1]) as f32,
            (center[2] - origin[2]) as f32,
        ];
        let [x, y, z] = view.project(local);
        if !(0.0..1.0).contains(&z) || !x.is_finite() || !y.is_finite() {
            continue;
        }
        let pos = egui::pos2(
            rect.min.x + (x * 0.5 + 0.5) * rect.width(),
            rect.min.y + (0.5 - y * 0.5) * rect.height(),
        );
        if !rect.contains(pos) {
            continue;
        }
        let galley = painter.layout_no_wrap(label, egui::FontId::proportional(11.0), palette.text);
        let pad = egui::vec2(4.0, 2.0);
        let size = galley.size() + pad * 2.0;
        let mut pill = egui::Rect::from_center_size(pos, size);
        let mut attempts = 0u8;
        while claimed.iter().any(|other| other.intersects(pill)) && attempts < 6 {
            pill = pill.translate(egui::vec2(0.0, -(size.y + 2.0)));
            attempts = attempts.saturating_add(1);
        }
        if !rect.intersects(pill) {
            continue;
        }
        claimed.push(pill);
        painter.rect(pill, 3.0, bg, stroke, egui::StrokeKind::Inside);
        painter.galley(pill.min + pad, galley, palette.text);
        drawn += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beamcraft_commands::part_creation::{NewPart, Outline, Shape};
    use beamcraft_engine::numbering_approval::{Currency, StoredStatus};
    use beamcraft_host::{revision::RevisionStore, storage::BlobStore};
    use std::time::{Duration, Instant};

    #[test]
    fn numbering_reviews_and_applies_a_proposal_without_the_cli() {
        let mut app = super::super::tests::headless().expect("a graphics adapter is required");
        let path = app
            .source
            .config_dir
            .as_ref()
            .unwrap()
            .join("numbering-store");
        std::fs::create_dir(&path).unwrap();
        app.source.store = path.clone();
        let worker = command::model_worker().unwrap();
        let control = command::control_for(Cancellation::default()).unwrap();
        let plate = worker::create_part_at(
            &worker,
            NewPart {
                store: path.clone(),
                actor: None,
                name: None,
                class: 0,
                material: None,
                plane: None,
                shape: Shape::Plate {
                    outline: Outline::Rectangle {
                        width_mm: 100.0,
                        length_mm: 200.0,
                    },
                    thickness_mm: 10.0,
                    thickness_side: None,
                },
            },
            &control,
        )
        .unwrap();
        let store = RevisionStore::new(BlobStore::new(&path).unwrap());
        let before = store.head().unwrap().unwrap();
        let poll = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while app.numbering.busy() && Instant::now() < deadline {
                app.poll_numbering();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.numbering.busy(), "numbering did not finish");
        };

        app.numbering.plate_prefix = "П".into();
        app.numbering_preview();
        poll(&mut app);
        let preview = app.numbering.report.as_ref().unwrap();
        assert_eq!(preview.state, Currency::NotApproved);
        let group = preview.groups.first().unwrap();
        assert_eq!(group.position, "П1");
        assert_eq!(group.members, [plate.id]);
        assert_eq!(store.head().unwrap().unwrap().revision(), before.revision());

        app.numbering.plate_start = "9".into();
        app.numbering_approve();
        poll(&mut app);
        let refusal = app.numbering.note.as_ref().unwrap().as_ref().unwrap_err();
        assert!(
            refusal.contains("the model changed since the preview"),
            "{refusal}"
        );
        assert_eq!(store.head().unwrap().unwrap().revision(), before.revision());

        app.numbering.plate_start = "1".into();
        app.numbering_approve();
        poll(&mut app);
        let approved = app.numbering.report.as_ref().unwrap();
        assert_eq!(approved.state, Currency::Current);
        assert_eq!(approved.marked, 1);
        assert_eq!(approved.groups.first().unwrap().stored, StoredStatus::Same);
        assert_ne!(store.head().unwrap().unwrap().revision(), before.revision());
        std::fs::remove_dir_all(path).unwrap();
    }
}
