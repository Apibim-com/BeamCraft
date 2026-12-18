// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Choosing what a click selects, and the cut records of parts (#851):
//! - Tab over a resting pointer steps through everything under it, nearest first: the cut
//!   or hole whose face is hit, the part, then the parts behind. A click selects the one
//!   offered; moving the pointer starts again from the nearest.
//! - Every cut, fitting, chamfer and hole of a part has a small mark on its face, like the
//!   centre marks of hole groups. Clicking a mark selects that record. The marks are a view
//!   setting that can be turned off; they never change the model.
//! - A selected record shows in the properties panel, where a plane record can be changed
//!   and any record removed, through the same commands as the CLI.

use super::App;
use crate::command;
use crate::edit::Ray;
use crate::tools::ToolError;
use beamcraft_commands::part_view::Fabrication;
use beamcraft_commands::worker::{CuttingPlane, FabricatePart, FabricationEdit, fabricate_part_at};
use beamcraft_engine::ElementId;
use beamcraft_engine::view_clipping::ClipPlane;
use beamcraft_engine::views::{PickCandidate, RecordKind};
use beamcraft_host::control::Cancellation;
use beamcraft_model::id::OpId;
use std::sync::mpsc::channel;
use steel::model::command::KeepSide;

/// How far the pointer may drift before a Tab cycle starts over, in points.
const STILL: f32 = 3.0;
/// Pointer distance that hits a record mark, in points.
const MARK_RADIUS: f32 = 7.0;

/// The candidates under a resting pointer and the one Tab offers now.
pub(crate) struct PickCycle {
    pos: egui::Pos2,
    candidates: Vec<PickCandidate>,
    index: usize,
}

/// The record marks of one loaded snapshot, computed once per snapshot.
#[derive(Default)]
pub(crate) struct RecordMarks {
    /// The snapshot the marks were computed from (pointer identity).
    from: usize,
    marks: Vec<(ElementId, RecordKind, u16, [f64; 3])>,
}

/// The record panel's edit fields for a selected plane record (part-local values).
pub(crate) struct RecordForm {
    /// The record the fields were loaded from: (part, kind, ordinal).
    of: Option<(ElementId, RecordKind, u16)>,
    point: [String; 3],
    normal: [String; 3],
    keep_positive: bool,
}

impl Default for RecordForm {
    fn default() -> Self {
        Self {
            of: None,
            point: Default::default(),
            normal: Default::default(),
            keep_positive: true,
        }
    }
}

/// The plain name of a record kind for the window.
fn record_label(kind: &str) -> &'static str {
    match kind {
        "plane" => "Cut",
        "hole" => "Hole",
        "polygon_cut" => "Polygon cut",
        "part_cut" => "Part cut",
        _ => "Cut",
    }
}

fn number(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

impl App {
    /// Recomputes the record marks when the snapshot on screen changed.
    pub(super) fn refresh_record_marks(&mut self) {
        let Some(loaded) = &self.loaded else {
            self.record_marks = RecordMarks::default();
            return;
        };
        let key = std::sync::Arc::as_ptr(&loaded.snapshot) as usize;
        if self.record_marks.from == key {
            return;
        }
        let snapshot = &loaded.snapshot;
        let marks = snapshot
            .elements()
            .iter()
            .flat_map(|element| {
                beamcraft_engine::views::record_marks(snapshot, &element.id)
                    .into_iter()
                    .map(|(kind, ordinal, at)| (element.id, kind, ordinal, at))
            })
            .collect();
        self.record_marks = RecordMarks { from: key, marks };
    }

    /// Whether a record is the one selected now.
    fn is_picked(&self, part: ElementId, kind: RecordKind, ordinal: u16) -> bool {
        self.picked_record == Some((part, kind, ordinal))
    }

    /// Draws a small diamond on each record of the parts the view shows.
    pub(super) fn paint_record_marks(
        &self,
        painter: &egui::Painter,
        rect: egui::Rect,
        view: &crate::camera::View,
        origin: [f64; 3],
        planes: &[ClipPlane],
        palette: crate::theme::Palette,
    ) {
        if !self.show_cuts {
            return;
        }
        let offered = self
            .pick_cycle
            .as_ref()
            .and_then(|c| c.candidates.get(c.index).copied());
        for &(part, kind, ordinal, at) in &self.record_marks.marks {
            if !planes.iter().all(|plane| plane.distance(at) >= 0.0) {
                continue;
            }
            let Some(screen) = crate::grid::project(at, rect, view, origin) else {
                continue;
            };
            let strong = self.is_picked(part, kind, ordinal)
                || offered
                    == Some(PickCandidate::Record {
                        part,
                        kind,
                        ordinal,
                    });
            let (size, width, alpha) = if strong {
                (6.0, 2.0, 255)
            } else {
                (4.0, 1.25, 175)
            };
            let colour = egui::Color32::from_rgba_unmultiplied(
                palette.link.r(),
                palette.link.g(),
                palette.link.b(),
                alpha,
            );
            let points = vec![
                screen + egui::vec2(0.0, -size),
                screen + egui::vec2(size, 0.0),
                screen + egui::vec2(0.0, size),
                screen + egui::vec2(-size, 0.0),
            ];
            painter.add(egui::Shape::closed_line(
                points,
                egui::Stroke::new(width, colour),
            ));
        }
    }

    /// The record mark under the pointer, nearest to it.
    pub(super) fn hit_record_mark(
        &self,
        rect: egui::Rect,
        view: &crate::camera::View,
        pointer: egui::Pos2,
    ) -> Option<(ElementId, RecordKind, u16)> {
        if !self.show_cuts {
            return None;
        }
        let origin = self.view_origin();
        let mut best: Option<(f32, (ElementId, RecordKind, u16))> = None;
        for &(part, kind, ordinal, at) in &self.record_marks.marks {
            let Some(screen) = crate::grid::project(at, rect, view, origin) else {
                continue;
            };
            let distance = screen.distance(pointer);
            if distance <= MARK_RADIUS && best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, (part, kind, ordinal)));
            }
        }
        best.map(|(_, record)| record)
    }

    /// Tab over a resting pointer: offers the next candidate under it.
    pub(super) fn cycle_pick(&mut self, pos: egui::Pos2, ray: Ray) {
        let still = self
            .pick_cycle
            .as_ref()
            .is_some_and(|c| c.pos.distance(pos) <= STILL && !c.candidates.is_empty());
        if still {
            if let Some(cycle) = &mut self.pick_cycle {
                cycle.index = (cycle.index + 1) % cycle.candidates.len();
            }
        } else {
            let Some(loaded) = &self.loaded else {
                return;
            };
            let view = self.views.active_view();
            let hidden = view
                .and_then(|v| self.views.overlays.get(&v.id))
                .map(|o| o.overlay.hidden().clone())
                .unwrap_or_default();
            let candidates = beamcraft_engine::views::pick_candidates(
                &loaded.snapshot,
                view,
                ray.origin,
                ray.direction,
                self.selection.filter(),
                &hidden,
                self.cut.as_ref(),
                self.show_cuts,
            )
            .unwrap_or_default();
            // The first Tab moves past what a plain click would take.
            let index = usize::from(candidates.len() > 1);
            self.pick_cycle = Some(PickCycle {
                pos,
                candidates,
                index,
            });
        }
        self.props_note = self.pick_cycle.as_ref().and_then(|cycle| {
            let offered = cycle.candidates.get(cycle.index)?;
            Some(Ok(format!(
                "Tab {} of {}: {}. Click to select it.",
                cycle.index + 1,
                cycle.candidates.len(),
                self.candidate_name(offered),
            )))
        });
    }

    /// Forgets the Tab cycle when the pointer has moved away from where it started.
    pub(super) fn drop_moved_cycle(&mut self, pos: Option<egui::Pos2>) {
        if self
            .pick_cycle
            .as_ref()
            .is_some_and(|c| pos.is_none_or(|p| c.pos.distance(p) > STILL))
        {
            self.pick_cycle = None;
        }
    }

    fn candidate_name(&self, candidate: &PickCandidate) -> String {
        let part_name = |id: &ElementId| {
            self.loaded
                .as_ref()
                .and_then(|l| l.snapshot.element(id))
                .map_or_else(|| "part".to_owned(), |e| e.kind.as_token().to_owned())
        };
        match candidate {
            PickCandidate::Part(id) => part_name(id),
            PickCandidate::Record {
                part,
                kind: RecordKind::Plane,
                ordinal,
            } => format!("cut {} of the {}", ordinal + 1, part_name(part)),
            PickCandidate::Record {
                part,
                kind: RecordKind::Through,
                ordinal,
            } => format!("hole or cut-out {} of the {}", ordinal + 1, part_name(part)),
        }
    }

    /// The candidate a click at `pos` takes from the Tab cycle, when one is offered there.
    pub(super) fn take_cycled(&mut self, pos: egui::Pos2) -> Option<PickCandidate> {
        let cycle = self.pick_cycle.take()?;
        (cycle.pos.distance(pos) <= STILL)
            .then(|| cycle.candidates.get(cycle.index).copied())
            .flatten()
    }

    /// Selects a candidate: its part, and for a record the record as well.
    pub(super) fn select_candidate(&mut self, candidate: PickCandidate, ray: Ray, toggle: bool) {
        self.forced_pick = Some(candidate.part().to_string());
        self.start_select_with_modifier(ray, toggle);
        self.picked_record = match candidate {
            PickCandidate::Record {
                part,
                kind,
                ordinal,
            } => Some((part, kind, ordinal)),
            PickCandidate::Part(_) => None,
        };
    }

    /// The record of the selected part the panel shows, when one is selected.
    fn picked_fabrication(&self) -> Option<Fabrication> {
        let (part, kind, ordinal) = self.picked_record?;
        let details = self.props.details()?;
        if details.id != part.to_string() {
            return None;
        }
        details
            .fabrication
            .iter()
            .find(|record| {
                record.ordinal == ordinal && record.is_plane() == (kind == RecordKind::Plane)
            })
            .cloned()
    }

    /// The record section at the top of the properties panel; `true` when it was drawn.
    pub(super) fn record_panel(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::kit;
        let Some(record) = self.picked_fabrication() else {
            return false;
        };
        let Some(key) = self.picked_record else {
            return false;
        };
        if self.record_form.of != Some(key) {
            self.record_form = RecordForm {
                of: Some(key),
                ..RecordForm::default()
            };
            if let Some((point, normal, keep_positive)) = record.plane {
                self.record_form.point = point.map(|v| format!("{v:.1}"));
                self.record_form.normal = normal.map(|v| format!("{v:.4}"));
                self.record_form.keep_positive = keep_positive;
            }
        }
        let busy = self.fit.busy() || self.other_command_running();
        let title = record_label(&record.kind);
        kit::section(ui, "record", title, true, |ui| {
            kit::prop_info(ui, "Record", Some(&record.operation_id), "");
            if record.plane.is_some() {
                ui.label(
                    egui::RichText::new("Plane in the part's own coordinates")
                        .size(11.0)
                        .color(crate::theme::Palette::current(ui).muted),
                );
                for (label, value) in ["Point X, mm", "Point Y, mm", "Point Z, mm"]
                    .into_iter()
                    .zip(&mut self.record_form.point)
                {
                    super::field(ui, label, value);
                }
                for (label, value) in ["Normal X", "Normal Y", "Normal Z"]
                    .into_iter()
                    .zip(&mut self.record_form.normal)
                {
                    super::field(ui, label, value);
                }
                kit::prop_row(ui, "Keep side", |ui| {
                    ui.radio_value(&mut self.record_form.keep_positive, true, "Positive");
                    ui.radio_value(&mut self.record_form.keep_positive, false, "Negative");
                });
            }
            kit::prop_row(ui, "", |ui| {
                if record.plane.is_some()
                    && crate::theme::button(ui, crate::theme::Kind::Primary, "Apply", !busy)
                        .clicked()
                {
                    self.update_picked_record(&record);
                }
                if crate::theme::button(ui, crate::theme::Kind::Secondary, "Remove", !busy)
                    .clicked()
                {
                    self.remove_picked_record(&record);
                }
            });
        });
        true
    }

    fn update_picked_record(&mut self, record: &Fabrication) {
        let form = &self.record_form;
        let read = |values: &[String; 3], label: &str| -> Result<[f64; 3], String> {
            let mut out = [0.0; 3];
            for (slot, text) in out.iter_mut().zip(values) {
                *slot = number(text).ok_or_else(|| format!("{label}: enter a number."))?;
            }
            Ok(out)
        };
        let edit = (|| {
            Ok(FabricationEdit::UpdateCut {
                operation_id: OpId::parse(&record.operation_id)
                    .map_err(|error| error.to_string())?,
                plane: CuttingPlane {
                    point_mm: read(&form.point, "Point")?,
                    normal: read(&form.normal, "Normal")?,
                    keep: if form.keep_positive {
                        KeepSide::Positive
                    } else {
                        KeepSide::Negative
                    },
                },
            })
        })();
        self.run_record_edit(edit, "Cut changed.");
    }

    fn remove_picked_record(&mut self, record: &Fabrication) {
        let edit = OpId::parse(&record.operation_id)
            .map_err(|error| error.to_string())
            .map(|id| {
                if record.is_plane() {
                    FabricationEdit::RemoveCut(id)
                } else {
                    FabricationEdit::RemoveHole(id)
                }
            });
        self.picked_record = None;
        self.run_record_edit(edit, "Removed.");
    }

    fn run_record_edit(&mut self, edit: Result<FabricationEdit, String>, done: &'static str) {
        let Some((part, ..)) = self.record_form.of else {
            return;
        };
        let edit = match edit {
            Ok(edit) => edit,
            Err(message) => {
                self.props_note = Some(Err(message));
                return;
            }
        };
        let request = FabricatePart {
            store: self.source.store.clone(),
            actor: self.source.actor.clone(),
            target: part,
            edit,
        };
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-record-edit".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    fabricate_part_at(&worker, request, &control)?;
                    Ok::<_, ToolError>(done.to_owned())
                })();
                let _ = tx.send(result);
            });
        match spawned {
            // The record edit reports through the fit benches' job, which reloads the model.
            Ok(_) => self.fit.commit_job = Some(rx),
            Err(_) => self.props_note = Some(Err("The command could not be started.".into())),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_click_takes_what_tab_offered_only_where_it_was_offered() {
        let Some(mut app) = super::super::tests::headless() else {
            return;
        };
        let part = ElementId::parse("019a7bf0-0000-7000-8000-000000000001").unwrap();
        let record = PickCandidate::Record {
            part,
            kind: RecordKind::Plane,
            ordinal: 0,
        };
        let offer = |app: &mut App| {
            app.pick_cycle = Some(PickCycle {
                pos: egui::pos2(100.0, 100.0),
                candidates: vec![record, PickCandidate::Part(part)],
                index: 1,
            });
        };
        offer(&mut app);
        assert_eq!(
            app.take_cycled(egui::pos2(101.0, 100.0)),
            Some(PickCandidate::Part(part))
        );
        assert!(app.pick_cycle.is_none());
        offer(&mut app);
        assert_eq!(app.take_cycled(egui::pos2(140.0, 100.0)), None);
        offer(&mut app);
        app.drop_moved_cycle(Some(egui::pos2(102.0, 101.0)));
        assert!(app.pick_cycle.is_some());
        app.drop_moved_cycle(Some(egui::pos2(120.0, 100.0)));
        assert!(app.pick_cycle.is_none());
        assert_eq!(record.part(), part);
        assert_eq!(record_label("polygon_cut"), "Polygon cut");
    }
}
