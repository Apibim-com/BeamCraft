// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! V18: the contour edit handles of the selected flat plate. The selected plate's authored
//! contour ([`PlateContour`], read from the same `inspect-elements` reply as the rest of the
//! panel) draws a vertex grip on every vertex — hollow once a corner treatment is authored
//! there — a grip on the middle of every edge, and the edges themselves take a drag. The
//! gestures: dragging a vertex grip moves that vertex, dragging an edge's middle grip inserts
//! a sharp vertex there, Alt+Shift-click on a vertex grip deletes it, a click on a
//! vertex grip selects its corner properties, and dragging the edge line translates the
//! whole edge. Every gesture commits the same A12.3 command a user types ([`ContourEdit`]), so
//! one gesture is one CLI command, one revision and one undo unit, and the saved result is the
//! CLI's by construction.
//!
//! The preview during a drag is the same point arithmetic the CLI edit performs; the commit
//! happens once, on release. A drag that never leaves the grip (a confirming click) commits
//! nothing; a click selects a vertex for keyboard movement. The grips and the
//! corner editor are dormant outside the Select bench and while a creation tool or a view pick
//! owns the pointer, so no other picker loses its clicks.

use super::{App, field, workbench};
use crate::command;
use crate::edit::{PlateContour, Ray, ndc_of, ray_through};
use crate::theme::{BRAND, BRAND_LIGHT, TEAL};
use beamcraft_commands::edit::{ContourEdit, corner_with_saved_offsets};
use beamcraft_commands::worker::{EditContour, edit_contour_at};
use beamcraft_engine::{ElementId, solid::rotate_vector};
use beamcraft_host::control::Cancellation;
use beamcraft_model::limits::COORDINATE_CAP_MM;
#[cfg(test)]
use egui::Color32;
use egui::{Pos2, Rect, Response, Stroke, Vec2};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use steel::model::command::{CornerStyle, CornerTreatment};

/// A grip the pointer grabbed: the vertex or edge it belongs to and the in-plane point the
/// drag currently names. The point is what the release commits.
#[derive(Debug, Clone, PartialEq)]
struct Drag {
    /// The grip the drag began on.
    grip: Grip,
    /// The drag's in-plane point, plate-local millimetres; for an edge-line drag the delta
    /// `to - from` is what the release commits.
    to: [f64; 2],
    /// The in-plane point the grab named; an edge-line drag moves by the difference.
    from: [f64; 2],
}

/// A press over a grip that has not yet become a drag: a confirming click commits nothing.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pending {
    /// The grip under the press.
    grip: Grip,
    /// Where the press landed.
    at: Pos2,
}

/// Which grip of the contour the pointer works on: a vertex, or an edge by its middle.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Grip {
    /// The contour vertex at this position.
    Vertex(usize),
    /// The edge at this position (it joins vertices `i` and `i + 1`), by its middle grip.
    Edge(usize),
    /// The edge at this position, by its drawn line: the drag translates both of its end
    /// vertices (`move-plate-edge`).
    EdgeLine(usize),
}

fn corner_label(style: CornerStyle) -> &'static str {
    match style {
        CornerStyle::Sharp => "Sharp",
        CornerStyle::Chamfer => "Straight cut",
        CornerStyle::Round => "Rounding",
        CornerStyle::Arc => "Arc",
        CornerStyle::ArcPoint => "Arc through point",
        CornerStyle::Square => "Perpendicular notch",
        CornerStyle::SquareParallel => "Parallel notch",
        CornerStyle::LineArc => "Line and arc",
    }
}

/// The corner editor open on one vertex (V18 slice 2): the element it was opened on, the
/// vertex, the chosen kind and the typed parameters.
/// Prefilled from the corner's present treatment. The element id is part of the state: the
/// commit always targets the current selection, so an editor that outlived its selection or an
/// accepted edit that shifted the vertex indices would author on the wrong plate or vertex.
#[derive(Debug, Clone, PartialEq)]
struct CornerEditor {
    /// The id of the selection the editor was opened on.
    element: String,
    /// The position of the vertex in the authored contour.
    vertex: usize,
    form: CornerForm,
}

/// The treatment fields shared by the single-corner and point-selection inspectors.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CornerForm {
    /// The kind the form edits.
    mode: Option<CornerStyle>,
    /// The radius or cut distance along the previous edge, as typed.
    first_dimension: String,
    /// The cut distance along the next edge, as typed.
    next_edge: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CornerInputError {
    Incomplete,
    Invalid(String),
}

/// Opens the corner editor on `vertex` of the plate `element`, prefilled with the treatment
/// the contour already authors there, if any.
fn corner_editor(element: &str, contour: &PlateContour, vertex: usize) -> CornerEditor {
    CornerEditor {
        element: element.to_owned(),
        vertex,
        form: CornerForm::new(Some(contour.corner_of(vertex))),
    }
}

impl CornerForm {
    /// `None` means the selection contains different treatments. `Some(None)` means sharp.
    pub(super) fn new(common: Option<Option<CornerTreatment>>) -> Self {
        let (mode, [a, b], _) = common.flatten().map_or(
            (CornerStyle::Sharp, [0.0; 2], [0.0; 2]),
            CornerTreatment::components,
        );
        let display = |value: f64| {
            if value == 0.0 {
                String::new()
            } else {
                format!("{value:?}")
            }
        };
        let (first_dimension, next_edge) = match mode.dimension_count() {
            1 => (display(a), String::new()),
            2 => (display(a), display(b)),
            _ => (String::new(), String::new()),
        };
        Self {
            mode: common.map(|_| mode),
            first_dimension,
            next_edge,
        }
    }

    /// Reuses the first dimension across shapes and prefills an empty next edge from it.
    fn set_shape(&mut self, mode: Option<CornerStyle>) {
        if self.mode != mode
            && mode.is_some_and(|style| style.dimension_count() == 2)
            && self.next_edge.trim().is_empty()
        {
            self.next_edge.clone_from(&self.first_dimension);
        }
        self.mode = mode;
    }

    /// Keeps the dimensions that the saved shape does not use while the same corner stays open.
    fn retain_hidden_dimensions(&mut self, previous: &Self) {
        let count = self.mode.map_or(0, CornerStyle::dimension_count);
        if count == 0 {
            self.first_dimension.clone_from(&previous.first_dimension);
        }
        if count < 2 {
            self.next_edge.clone_from(&previous.next_edge);
        }
    }

    /// Validates the active fields. An incomplete form cannot be applied. `Ok(None)` means a
    /// sharp corner.
    pub(super) fn treatment(&self) -> Result<Option<CornerTreatment>, CornerInputError> {
        use CornerInputError::{Incomplete, Invalid};

        let mode = self.mode.ok_or(Incomplete)?;
        let number = |field: &str, text: &str| -> Result<f64, CornerInputError> {
            let text = text.trim();
            if text.is_empty() {
                return Err(Incomplete);
            }
            let value = text
                .parse::<f64>()
                .map_err(|_| Invalid(format!("{field} must be a number.")))?;
            if !value.is_finite() {
                return Err(Invalid(format!("{field} must be finite.")));
            }
            if value <= 0.0 {
                return Err(Invalid(format!("{field} must be positive.")));
            }
            if value > COORDINATE_CAP_MM {
                return Err(Invalid(format!("{field} exceeds the coordinate cap.")));
            }
            Ok(value)
        };
        let dimensions = match mode.dimension_count() {
            0 => [0.0; 2],
            1 => [number("Radius", &self.first_dimension)?, 0.0],
            _ => {
                let previous = number("Previous edge", &self.first_dimension)?;
                let next = if mode == CornerStyle::Chamfer && self.next_edge.trim().is_empty() {
                    previous
                } else {
                    number("Next edge", &self.next_edge)?
                };
                [previous, next]
            }
        };
        Ok(CornerTreatment::new(mode, dimensions, [0.0; 2]))
    }

    pub(super) fn draw(&mut self, ui: &mut egui::Ui, title: &str, enabled: bool) {
        crate::kit::type_box(ui, crate::theme::Icon::End, title);
        ui.add_enabled_ui(enabled, |ui| {
            crate::kit::section(ui, "plate-corner", "Corner treatment", true, |ui| {
                let mut choices = Vec::with_capacity(CornerStyle::ALL.len() + 1);
                if self.mode.is_none() {
                    choices.push((None, "Mixed"));
                }
                choices.extend(CornerStyle::ALL.map(|style| (Some(style), corner_label(style))));
                let mut mode = self.mode;
                crate::kit::prop_choice(ui, "corner-shape", "Shape", &mut mode, &choices);
                self.set_shape(mode);
                let Some(mode) = self.mode else { return };
                match mode.dimension_count() {
                    1 => field(ui, "Radius, mm", &mut self.first_dimension),
                    2 => {
                        field(ui, "Previous edge, mm", &mut self.first_dimension);
                        let next = egui::TextEdit::singleline(&mut self.next_edge)
                            .char_limit(crate::tools::MAX_TEXT);
                        let next = if mode == CornerStyle::Chamfer {
                            next.hint_text("Same as previous")
                        } else {
                            next
                        };
                        crate::kit::prop_text_edit(ui, "Next edge, mm", next);
                        if mode == CornerStyle::LineArc {
                            ui.label("The smaller value is the arc radius.");
                        }
                    }
                    _ => {}
                }
            });
        });
        if let Err(CornerInputError::Invalid(message)) = self.treatment() {
            ui.colored_label(egui::Color32::RED, message);
        }
    }
}

/// A screen hit radius in points: a press within this distance of a grip takes the grip.
const GRIP_RADIUS: f32 = 8.0;

/// A hit radius in points for the edge line itself, narrower than a grip's: the line takes the
/// press only where no grip does.
const EDGE_LINE_RADIUS: f32 = 6.0;

/// A press becomes a drag once the pointer moves this far, so a confirming click never runs a
/// command.
const PROMOTE_DISTANCE: f32 = 4.0;

/// The state of the contour grips: the drag in progress, the corner editor and the commit in
/// flight.
#[derive(Default)]
pub(crate) struct Grips {
    /// The active grip drag, if any.
    drag: Option<Drag>,
    /// A press over a grip that has not yet been promoted to a drag.
    pending: Option<Pending>,
    /// The selected corner and its property draft.
    corner: Option<CornerEditor>,
    /// The corner is waiting for the selection read after a successful edit.
    corner_refreshing: bool,
    /// A keyboard move waiting for its destination in the plate plane.
    moving_vertex: bool,
    /// The contour edit running on a worker thread.
    job: Option<ContourWrite>,
}

impl Grips {
    /// Whether a grip owns the pointer for a pending or active drag.
    pub(crate) fn holds_pointer(&self) -> bool {
        self.drag.is_some() || self.pending.is_some()
    }

    /// Whether a contour edit command is running on a worker: part of the window's
    /// single-flight rule, so no other write starts while one is in the air, and no second
    /// spawn orphans this job's receiver.
    pub(crate) fn running(&self) -> bool {
        self.job.is_some()
    }
}

/// The grips of one contour in screen points: every vertex as `(position, point)` and every
/// edge middle as `(position, point)`. A vertex whose projection is behind the camera or not
/// finite gets no grip; an edge needs both of its ends projected.
type ScreenGrips = (Vec<(usize, Pos2)>, Vec<(usize, Pos2)>);

/// The contour's grips in screen points. A vertex whose projection is behind the camera or not
/// finite gets no grip; an edge needs both of its ends projected.
fn grips_screen(
    contour: &PlateContour,
    view: &crate::camera::View,
    rect: Rect,
    origin: [f64; 3],
) -> ScreenGrips {
    let placed = contour.placed_points();
    let count = placed.len();
    let projected: Vec<Option<Pos2>> = placed
        .iter()
        .map(|p| project(p, origin, view, rect))
        .collect();
    let mut edges = Vec::new();
    for (i, a) in projected.iter().enumerate() {
        if let (Some(a), Some(Some(b))) = (a, projected.get((i + 1) % count)) {
            edges.push((i, Pos2::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)));
        }
    }
    let vertices = projected
        .into_iter()
        .enumerate()
        .filter_map(|(i, p)| p.map(|p| (i, p)))
        .collect();
    (vertices, edges)
}

/// The screen point of a world-millimetre point in the pane, or `None` when it is behind the
/// camera or not finite. The same projection the selection outline uses.
pub(super) fn project(
    point: &[f64; 3],
    origin: [f64; 3],
    view: &crate::camera::View,
    rect: Rect,
) -> Option<Pos2> {
    let local = std::array::from_fn(|i| {
        (point.get(i).copied().unwrap_or(0.0) - origin.get(i).copied().unwrap_or(0.0)) as f32
    });
    let [x, y, z] = view.project(local);
    ((0.0..1.0).contains(&z) && x.is_finite() && y.is_finite()).then(|| {
        Pos2::new(
            rect.min.x + (x * 0.5 + 0.5) * rect.width(),
            rect.min.y + (0.5 - y * 0.5) * rect.height(),
        )
    })
}

/// The grip under `pos`, if any: the nearest grip inside the radius wins, and a vertex grip
/// wins over an edge middle at the same spot, so a short edge's grips never fight.
fn grip_at(
    vertices: &[(usize, Pos2)],
    edges: &[(usize, Pos2)],
    count: usize,
    pos: Pos2,
) -> Option<Grip> {
    let nearest = |points: &[(usize, Pos2)]| {
        points
            .iter()
            .filter(|(_, p)| p.distance(pos) <= GRIP_RADIUS)
            .min_by(|a, b| a.1.distance(pos).total_cmp(&b.1.distance(pos)))
            .map(|(i, _)| *i)
    };
    if let Some(vertex) = nearest(vertices) {
        return Some(Grip::Vertex(vertex));
    }
    if let Some(edge) = nearest(edges) {
        return Some(Grip::Edge(edge));
    }
    // No grip under the press: the edge line itself takes it, where it runs within its own
    // (narrower) radius, so dragging the line moves the edge.
    let at = |index: usize| vertices.iter().find(|(i, _)| *i == index).map(|(_, p)| *p);
    let mut line: Option<(usize, f32)> = None;
    for (i, a) in vertices {
        let b = at((i + 1) % count);
        if let Some(b) = b {
            let distance = segment_distance(*a, b, pos);
            if distance <= EDGE_LINE_RADIUS && line.is_none_or(|(_, best)| distance < best) {
                line = Some((*i, distance));
            }
        }
    }
    line.map(|(i, _)| Grip::EdgeLine(i))
}

/// The distance from `pos` to the segment `a`–`b` in points; beyond the segment's ends the
/// distance to the nearer end counts, so a press near a vertex grip never takes the line.
fn segment_distance(a: Pos2, b: Pos2, pos: Pos2) -> f32 {
    let along_x = b.x - a.x;
    let along_y = b.y - a.y;
    let length_squared = along_x * along_x + along_y * along_y;
    if length_squared <= f32::EPSILON {
        return a.distance(pos);
    }
    let t = (((pos.x - a.x) * along_x + (pos.y - a.y) * along_y) / length_squared).clamp(0.0, 1.0);
    let foot = Pos2::new(a.x + t * along_x, a.y + t * along_y);
    foot.distance(pos)
}

/// Where `ray` crosses the plate's plane (the placement translation with the placement's local
/// `z` axis as its normal), or `None` when the ray is parallel to it, crosses it behind the
/// camera or lands outside the coordinate cap.
fn plane_point(contour: &PlateContour, ray: &Ray) -> Option<[f64; 3]> {
    let normal = rotate_vector([0.0, 0.0, 1.0], contour.orientation_xyzw);
    let [nx, ny, nz] = normal;
    let [dx, dy, dz] = ray.direction;
    let [ox, oy, oz] = ray.origin;
    let [tx, ty, tz] = contour.translation_mm;
    let denom = nx * dx + ny * dy + nz * dz;
    if !denom.is_finite() || denom.abs() < 1e-9 {
        return None;
    }
    let t = ((tx - ox) * nx + (ty - oy) * ny + (tz - oz) * nz) / denom;
    if !t.is_finite() || t <= 0.0 {
        return None;
    }
    let point = [ox + t * dx, oy + t * dy, oz + t * dz];
    (point
        .iter()
        .all(|v| v.is_finite() && v.abs() <= COORDINATE_CAP_MM))
    .then_some(point)
}

/// The in-plane point the pointer names on the plate plane: pixel to ray to plane to the
/// plate-local `x`, `y`. `None` when any step refuses; the drag keeps its last valid point.
fn drag_point(
    contour: &PlateContour,
    view: &crate::camera::View,
    rect: Rect,
    origin: [f64; 3],
    pos: Pos2,
) -> Option<[f64; 2]> {
    let ray = grip_ray(view, rect, origin, pos)?;
    contour.local_point(plane_point(contour, &ray)?)
}

fn grip_ray(view: &crate::camera::View, rect: Rect, origin: [f64; 3], pos: Pos2) -> Option<Ray> {
    let ndc = ndc_of(
        [pos.x, pos.y],
        [rect.min.x, rect.min.y],
        [rect.width(), rect.height()],
    )?;
    ray_through(view, ndc, origin)
}

/// The contour a drag preview shows: the authored points with the drag's edit applied, the same
/// arithmetic the CLI edit runs. The corner list stays untouched by the preview: the evaluated
/// body shows the treatments after the commit's reload.
fn preview_points(contour: &PlateContour, drag: &Drag) -> PlateContour {
    let mut preview = contour.clone();
    let count = preview.points.len();
    match drag.grip {
        Grip::Vertex(i) => {
            if let Some(point) = preview.points.get_mut(i) {
                point[0] = drag.to[0];
                point[1] = drag.to[1];
            }
        }
        Grip::Edge(i) => {
            let z = preview.points.get(i).map_or(0.0, |p| p[2]);
            preview
                .points
                .insert((i + 1).min(count), [drag.to[0], drag.to[1], z]);
        }
        // The edge line drag translates both of its end vertices by the pointer's in-plane
        // travel, the same delta `move-plate-edge` commits.
        Grip::EdgeLine(i) => {
            let delta = [drag.to[0] - drag.from[0], drag.to[1] - drag.from[1]];
            for index in [i, (i + 1) % count] {
                if let Some(point) = preview.points.get_mut(index) {
                    point[0] += delta[0];
                    point[1] += delta[1];
                }
            }
        }
    }
    preview
}

/// Draws the selected plate's contour grips: vertex squares, edge-middle dots and, while a drag
/// is live, the preview contour that the release will commit. A preview with any vertex behind
/// the camera is skipped: a partial outline would suggest a shape the release will not commit.
pub(crate) fn paint(
    painter: &egui::Painter,
    rect: Rect,
    view: &crate::camera::View,
    origin: [f64; 3],
    contour: &PlateContour,
    grips: &Grips,
) {
    let (vertices, edges) = grips_screen(contour, view, rect, origin);
    if let Some(drag) = &grips.drag {
        let points = preview_points(contour, drag).placed_points();
        let mut screen = points
            .iter()
            .filter_map(|p| project(p, origin, view, rect))
            .collect::<Vec<_>>();
        if screen.len() == points.len()
            && screen.len() >= 3
            && let Some(first) = screen.first().copied()
        {
            screen.push(first);
            painter.add(egui::Shape::line(screen, Stroke::new(2.0, BRAND_LIGHT)));
        }
    }
    for (_, pos) in &edges {
        painter.circle_filled(*pos, 3.5, TEAL);
    }
    let active = grips.drag.as_ref().map(|d| d.grip).or_else(|| {
        grips
            .corner
            .as_ref()
            .map(|corner| Grip::Vertex(corner.vertex))
    });
    for (i, pos) in &vertices {
        let half = if active == Some(Grip::Vertex(*i)) {
            5.0
        } else {
            4.0
        };
        let rect = Rect::from_center_size(*pos, Vec2::splat(half * 2.0));
        if contour.corner_of(*i).is_some() {
            // A treated corner draws hollow: the authored vertex is editor-only, the evaluated
            // body shows the chamfer or the arc itself.
            painter.rect_stroke(
                rect,
                1.0,
                Stroke::new(2.0, BRAND_LIGHT),
                egui::StrokeKind::Outside,
            );
        } else {
            painter.rect_filled(rect, 1.0, BRAND);
            if active == Some(Grip::Vertex(*i)) {
                painter.rect_stroke(
                    rect,
                    1.0,
                    Stroke::new(1.0, BRAND_LIGHT),
                    egui::StrokeKind::Outside,
                );
            }
        }
    }
}

/// What a grip draws as: the vertex colour and the edge colour, in that order.
#[cfg(test)]
fn grip_colours() -> [Color32; 2] {
    [BRAND, TEAL]
}

struct ContourWrite {
    edit: ContourEdit,
    result: Receiver<Result<(), crate::tools::ToolError>>,
}

impl App {
    fn contour_snap_point(
        &self,
        ui: &egui::Ui,
        contour: &PlateContour,
        view: &crate::camera::View,
        rect: Rect,
        origin: [f64; 3],
        pos: Pos2,
    ) -> Option<[f64; 2]> {
        let ray = grip_ray(view, rect, origin, pos)?;
        let raw = plane_point(contour, &ray)?;
        let q = contour.orientation_xyzw;
        let frame = beamcraft_engine::work_plane::WorkPlane::new(
            contour.translation_mm,
            rotate_vector([1.0, 0.0, 0.0], q),
            rotate_vector([0.0, 1.0, 0.0], q),
        );
        let (world, kind) = frame
            .ok()
            .and_then(|frame| {
                self.snap_target(ray, raw, Some(frame), view, rect.height(), false)
                    .ok()
            })
            .unwrap_or((raw, None));
        if let Some(kind) = kind
            && let Some(at) = project(&world, origin, view, rect)
        {
            super::creation_panel::paint_snap_marker(&ui.painter_at(rect), at, kind, BRAND_LIGHT);
        }
        contour.local_point(world)
    }

    fn corner_target(&self) -> Option<(&CornerEditor, &PlateContour)> {
        let corner = self.contour.corner.as_ref()?;
        let selected = self.editor.selected()?;
        if selected.id != corner.element || self.props.selected() != Some(corner.element.as_str()) {
            return None;
        }
        let contour = selected.contour.as_ref()?;
        contour.points.get(corner.vertex)?;
        Some((corner, contour))
    }

    /// Whether the Select inspector belongs to a selected corner.
    pub(super) fn has_corner_properties(&self) -> bool {
        self.corner_target().is_some()
            && (!self.contour_grips_dormant() || self.contour.corner_refreshing)
    }

    /// Returns from corner selection to the plate, or cancels a pending corner move.
    pub(super) fn dismiss_contour_corner(&mut self) -> bool {
        if self.contour.moving_vertex {
            self.contour.moving_vertex = false;
            self.edit_note = Some(Ok("Cancelled.".into()));
            return true;
        }
        self.clear_contour_corner()
    }

    pub(super) fn clear_contour_corner(&mut self) -> bool {
        self.contour.corner_refreshing = false;
        self.contour.moving_vertex = false;
        self.contour.corner.take().is_some()
    }

    /// Rebuilds the draft from the fresh contour after a local edit.
    pub(super) fn refresh_contour_corner(&mut self) {
        if std::mem::take(&mut self.contour.corner_refreshing) {
            self.contour.corner = self.corner_target().map(|(previous, contour)| {
                let mut corner = corner_editor(&previous.element, contour, previous.vertex);
                corner.form.retain_hidden_dimensions(&previous.form);
                corner
            });
        }
    }

    /// Starts keyboard movement only when a grip of the current plate is selected.
    pub(super) fn arm_contour_vertex_move(&mut self) -> bool {
        if self.contour_grips_dormant()
            || self.contour.corner_refreshing
            || self.corner_target().is_none()
        {
            return false;
        }
        self.two_point = None;
        self.contour.moving_vertex = true;
        self.edit_note = Some(Ok(
            "Move corner: pick a destination in the plate plane (Esc cancels).".into(),
        ));
        true
    }

    /// Whether the contour grips take no input and draw nothing: a creation tool or a view pick
    /// owns the pointer, a bench other than Select owns the clicks (the weld pair pick and the
    /// annotation placement would lose them), or the selection's reading is stale against the
    /// head — a live refresh moved the element and the cached contour lags until the re-read
    /// lands, so the grips would float off the plate (issue 569 item 12).
    pub(super) fn contour_grips_dormant(&self) -> bool {
        self.beam_mode
            || self.plate_mode
            || self.source.read_only()
            || self.views.picking.is_some()
            || self.bench != workbench::Bench::Select
            || (self.selected_many.len() > 1
                && self
                    .editor
                    .selected()
                    .is_some_and(|s| self.selected_many.contains(&s.id)))
            || !matches!(self.props.state(), Some(crate::props::State::Current))
    }

    /// Feeds one frame of the pane's pointer to the contour grips. Returns true when the grips
    /// consumed the input: while a promoted drag runs nothing else may take the click, and the
    /// frame that releases a grip commits its edit. Grips stay dormant while
    /// [`App::contour_grips_dormant`] holds; a selection without a plate contour resets them.
    pub(crate) fn contour_input(
        &mut self,
        ui: &egui::Ui,
        response: &Response,
        view: &crate::camera::View,
    ) -> bool {
        let dormant = self.contour_grips_dormant();
        let Some(contour) = self
            .editor
            .selected()
            .and_then(|s| s.contour.clone())
            .filter(|_| !dormant)
        else {
            self.contour.drag = None;
            self.contour.pending = None;
            if !self.contour.corner_refreshing {
                self.clear_contour_corner();
            }
            return false;
        };
        if self.contour.corner.is_some() && self.corner_target().is_none() {
            self.clear_contour_corner();
        }
        let origin = self
            .loaded
            .as_ref()
            .map_or([0.0; 3], |l| l.summary.origin_mm);
        let rect = response.rect;
        let (esc, delete_corner) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::Escape),
                i.modifiers.alt && i.modifiers.shift,
            )
        });
        let pointer = response.interact_pointer_pos();
        let (vertices, edges) = grips_screen(&contour, view, rect, origin);

        if self.contour.moving_vertex {
            if esc {
                self.contour.moving_vertex = false;
                self.edit_note = Some(Ok("Cancelled.".into()));
            } else if let Some(pos) = pointer.or_else(|| response.hover_pos()) {
                let to = self.contour_snap_point(ui, &contour, view, rect, origin, pos);
                if response.clicked_by(egui::PointerButton::Primary)
                    && let Some(corner) = self.contour.corner.as_ref()
                {
                    if let Some(to) = to {
                        let vertex = corner.vertex;
                        self.contour.moving_vertex = false;
                        self.start_contour_commit(ContourEdit::MoveVertex { vertex, to });
                    } else {
                        self.edit_note = Some(Err(
                            "The cursor ray does not intersect the plate plane.".into(),
                        ));
                    }
                }
            }
            return true;
        }
        if self.two_point.is_some() {
            return false;
        }

        // A live drag: steer it, finish it, or drop it on Esc.
        if let Some(drag) = self.contour.drag.clone() {
            if esc {
                self.contour.drag = None;
                return true;
            }
            if response.drag_stopped_by(egui::PointerButton::Primary) {
                let to = pointer
                    .and_then(|pos| self.contour_snap_point(ui, &contour, view, rect, origin, pos))
                    .unwrap_or(drag.to);
                let edit = match drag.grip {
                    Grip::Vertex(i) => ContourEdit::MoveVertex { vertex: i, to },
                    Grip::Edge(i) => ContourEdit::InsertVertex { edge: i, at: to },
                    Grip::EdgeLine(i) => ContourEdit::MoveEdge {
                        edge: i,
                        delta: [to[0] - drag.from[0], to[1] - drag.from[1]],
                    },
                };
                self.contour.drag = None;
                self.start_contour_commit(edit);
                return true;
            }
            if response.dragged_by(egui::PointerButton::Primary)
                && let Some(pos) = pointer
                && let Some(to) = self.contour_snap_point(ui, &contour, view, rect, origin, pos)
                && let Some(live) = self.contour.drag.as_mut()
            {
                live.to = to;
            }
            return true;
        }

        // Promote a pressed grip on movement. A release without movement uses the click path.
        let pressed_grip = self.contour.pending.map(|pending| pending.grip);
        if let Some(pending) = self.contour.pending {
            if esc {
                self.contour.pending = None;
                return false;
            }
            let moved = pointer.is_some_and(|pos| pos.distance(pending.at) >= PROMOTE_DISTANCE);
            if moved
                && response.dragged_by(egui::PointerButton::Primary)
                && let Some(pos) = pointer
            {
                self.contour.pending = None;
                if let Some(to) = self.contour_snap_point(ui, &contour, view, rect, origin, pos) {
                    // The edge line moves by the pointer's in-plane travel: the grab's own
                    // in-plane point is the zero of that delta. A grab that names none (a view
                    // parallel to the plate) is no drag.
                    let from = match pending.grip {
                        Grip::EdgeLine(_) => {
                            drag_point(&contour, view, rect, origin, pending.at).unwrap_or(to)
                        }
                        _ => to,
                    };
                    self.contour.drag = Some(Drag {
                        grip: pending.grip,
                        to,
                        from,
                    });
                    return true;
                }
                // The pointer named no in-plane point (a view parallel to the plate): no drag,
                // no commit.
                return false;
            }
            if !response.is_pointer_button_down_on() {
                self.contour.pending = None;
            }
            if !response.clicked_by(egui::PointerButton::Primary) {
                return true;
            }
        }

        // A click selects a corner in the inspector. Alt+Shift-click deletes it.
        let Some(pos) = pointer else {
            return false;
        };
        if response.clicked_by(egui::PointerButton::Primary) {
            if let Some(Grip::Vertex(vertex)) =
                pressed_grip.or_else(|| grip_at(&vertices, &edges, contour.points.len(), pos))
                && let Some(selected) = self.editor.selected()
            {
                if delete_corner {
                    self.start_contour_commit(ContourEdit::DeleteVertex { vertex });
                } else if !self
                    .contour
                    .corner
                    .as_ref()
                    .is_some_and(|corner| corner.element == selected.id && corner.vertex == vertex)
                {
                    self.contour.corner = Some(corner_editor(&selected.id, &contour, vertex));
                    self.contour.corner_refreshing = false;
                }
                return true;
            }
            self.clear_contour_corner();
        }
        if response.is_pointer_button_down_on()
            && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary))
        {
            match grip_at(&vertices, &edges, contour.points.len(), pos) {
                Some(grip) => {
                    self.contour.pending = Some(Pending { grip, at: pos });
                    return true;
                }
                None => return false,
            }
        }
        false
    }

    /// Commits one contour edit in the isolated model worker.
    /// One command is one revision, so a released drag is exactly one undo unit.
    pub(crate) fn start_contour_commit(&mut self, edit: ContourEdit) {
        if self.other_command_running() {
            self.edit_note = Some(Err(
                "another command is running; wait for it to finish.".into()
            ));
            return;
        }
        let Some(selected) = self.editor.selected() else {
            return;
        };
        let id = match ElementId::parse(&selected.id) {
            Ok(id) => id,
            Err(error) => {
                self.edit_note = Some(Err(error.to_string()));
                return;
            }
        };
        let request = EditContour {
            store: self.source.store.clone(),
            id,
            actor: self.source.actor.clone(),
            expected_manifest: self
                .loaded
                .as_ref()
                .map(|loaded| loaded.snapshot.pin().revision().to_string()),
            edit: edit.clone(),
        };
        let (tx, rx) = channel();
        self.contour.job = Some(ContourWrite { edit, result: rx });
        let spawned = std::thread::Builder::new()
            .name("beamcraft-contour".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    edit_contour_at(&worker, request, &control)?;
                    Ok(())
                })();
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            self.contour.job = None;
            self.edit_note = Some(Err("the contour edit thread could not be started".into()));
        }
    }

    /// Draws the selected corner in the shared properties inspector.
    pub(super) fn corner_properties(&mut self, ui: &mut egui::Ui, editable: bool) {
        let enabled = editable && !self.contour.corner_refreshing && !self.contour.moving_vertex;
        let Some(corner) = self.contour.corner.as_mut() else {
            return;
        };
        corner
            .form
            .draw(ui, &format!("Plate corner {}", corner.vertex), enabled);
    }

    pub(super) fn corner_properties_ready(&self) -> bool {
        !self.contour.corner_refreshing && !self.contour.moving_vertex
    }

    pub(super) fn corner_property_edit(&self) -> Option<ContourEdit> {
        let (corner, contour) = self.corner_target()?;
        let saved = contour.corner_of(corner.vertex);
        let treatment = corner_with_saved_offsets(corner.form.treatment().ok()?, saved);
        (treatment != saved).then_some(ContourEdit::SetCorner {
            vertex: corner.vertex,
            treatment,
        })
    }

    pub(super) fn reset_corner_properties(&mut self) {
        self.contour.corner = self
            .corner_target()
            .map(|(corner, contour)| corner_editor(&corner.element, contour, corner.vertex));
    }

    /// Reads a finished contour edit: the accepted revision reloads the scene and the selection;
    /// a refusal reaches the status line with the engine's code, and an unknown outcome still
    /// reloads, because the command may have committed before it was stopped.
    pub(crate) fn poll_contour(&mut self) {
        let Some(job) = &self.contour.job else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(crate::tools::ToolError::local(
                "OUTCOME_UNKNOWN",
                "the contour edit thread ended without a result",
            )),
        };
        let edit = &job.edit;
        let done = match edit {
            ContourEdit::MoveVertex { .. } => "Moved the contour vertex",
            ContourEdit::InsertVertex { .. } => "Inserted a contour vertex",
            ContourEdit::DeleteVertex { .. } => "Deleted the contour vertex",
            ContourEdit::SetCorner { .. }
            | ContourEdit::SetCorners { .. }
            | ContourEdit::SetCornerOutlines { .. } => "Set the corner treatment",
            ContourEdit::MoveEdge { .. } => "Moved the contour edge",
        };
        let retain_corner = matches!(
            edit,
            ContourEdit::SetCorner { .. } | ContourEdit::MoveVertex { .. }
        );
        self.contour.job = None;
        match result {
            Ok(()) => {
                if retain_corner && self.corner_target().is_some() {
                    self.contour.corner_refreshing = true;
                } else {
                    self.clear_contour_corner();
                }
                self.invalidate_select();
                self.reload();
                self.edit_note = Some(Ok(format!("{done}.")));
                self.refresh_selection();
                if self.select_job.is_none() {
                    self.clear_contour_corner();
                }
                self.refresh_status();
            }
            Err(e) => {
                if matches!(
                    e.code.as_str(),
                    "OUTCOME_UNKNOWN" | "BASE_REVISION_MISMATCH"
                ) {
                    // The command may have committed before it was stopped: the same index
                    // hazard as an accepted edit.
                    self.clear_contour_corner();
                    self.invalidate_select();
                    self.reload();
                    self.refresh_selection();
                    self.refresh_status();
                }
                self.edit_note = Some(Err(e.to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::Camera;

    /// A unit-placement square, plate-local millimetres.
    fn square() -> PlateContour {
        PlateContour {
            points: vec![
                [0.0, 0.0, 0.0],
                [100.0, 0.0, 0.0],
                [100.0, 100.0, 0.0],
                [0.0, 100.0, 0.0],
            ],
            corners: Vec::new(),
            translation_mm: [10.0, 20.0, 30.0],
            orientation_xyzw: [0.0, 0.0, 0.0, 1.0],
        }
    }

    #[test]
    fn preview_moves_the_dragged_vertex_and_keeps_the_rest() {
        let contour = square();
        let preview = preview_points(
            &contour,
            &Drag {
                grip: Grip::Vertex(1),
                to: [40.0, 5.0],
                from: [40.0, 5.0],
            },
        );
        assert_eq!(preview.points.len(), 4);
        assert_eq!(preview.points.get(1), Some(&[40.0, 5.0, 0.0]));
        assert_eq!(preview.points.first(), Some(&[0.0, 0.0, 0.0]));
    }

    #[test]
    fn preview_translates_both_ends_of_the_dragged_edge_line() {
        let contour = square();
        let preview = preview_points(
            &contour,
            &Drag {
                grip: Grip::EdgeLine(1),
                to: [120.0, 40.0],
                from: [100.0, 0.0],
            },
        );
        assert_eq!(
            preview.points.len(),
            4,
            "the edge moves, no vertex is added"
        );
        assert_eq!(
            preview.points.get(1),
            Some(&[120.0, 40.0, 0.0]),
            "the edge's first end follows the delta"
        );
        assert_eq!(
            preview.points.get(2),
            Some(&[120.0, 140.0, 0.0]),
            "the edge's second end follows the same delta"
        );
        assert_eq!(preview.points.first(), Some(&[0.0, 0.0, 0.0]));
        assert_eq!(preview.points.last(), Some(&[0.0, 100.0, 0.0]));
    }

    #[test]
    fn preview_inserts_a_vertex_after_the_dragged_edge() {
        let contour = square();
        let preview = preview_points(
            &contour,
            &Drag {
                grip: Grip::Edge(2),
                to: [50.0, 100.0],
                from: [50.0, 100.0],
            },
        );
        assert_eq!(preview.points.len(), 5);
        assert_eq!(preview.points.get(3), Some(&[50.0, 100.0, 0.0]));
    }

    #[test]
    fn plane_point_crosses_only_ahead_of_the_camera() {
        let contour = square();
        let straight = Ray {
            origin: [10.0, 20.0, 100.0],
            direction: [0.0, 0.0, -1.0],
        };
        assert_eq!(plane_point(&contour, &straight), Some([10.0, 20.0, 30.0]));
        let parallel = Ray {
            origin: [0.0, 0.0, 100.0],
            direction: [1.0, 0.0, 0.0],
        };
        assert_eq!(plane_point(&contour, &parallel), None);
        let behind = Ray {
            origin: [10.0, 20.0, -100.0],
            direction: [0.0, 0.0, -1.0],
        };
        assert_eq!(plane_point(&contour, &behind), None);
    }

    #[test]
    fn a_vertex_grip_wins_over_an_edge_middle_at_the_same_spot() {
        let spot = Pos2::new(100.0, 100.0);
        let vertices = vec![(2, spot)];
        let edges = vec![(1, spot)];
        assert_eq!(grip_at(&vertices, &edges, 4, spot), Some(Grip::Vertex(2)));
        let only_edge = (vec![], edges.clone());
        assert_eq!(
            grip_at(&only_edge.0, &only_edge.1, 4, spot),
            Some(Grip::Edge(1))
        );
        let far = Pos2::new(100.0 + GRIP_RADIUS + 1.0, 100.0);
        assert_eq!(grip_at(&vertices, &edges, 4, far), None);
    }

    #[test]
    fn the_edge_line_takes_a_press_the_grips_do_not_claim() {
        // A long horizontal segment from (100,100) to (400,100); only its ends are grips.
        let vertices = vec![(0, Pos2::new(100.0, 100.0)), (1, Pos2::new(400.0, 100.0))];
        let middle = Pos2::new(250.0, 100.0);
        // No middle grip in the list: the line takes the press on its body.
        assert_eq!(grip_at(&vertices, &[], 2, middle), Some(Grip::EdgeLine(0)));
        // Just outside the line's radius, nothing answers.
        let off = Pos2::new(250.0, 100.0 + EDGE_LINE_RADIUS + 1.0);
        assert_eq!(grip_at(&vertices, &[], 2, off), None);
        // A middle grip on the line claims the press before the line does.
        let mid_grip = vec![(0, middle)];
        assert_eq!(
            grip_at(&vertices, &mid_grip, 2, middle),
            Some(Grip::Edge(0))
        );
        // The vertex grip wins where the line runs into it.
        let near_end = Pos2::new(104.0, 100.0);
        assert_eq!(
            grip_at(&vertices, &mid_grip, 2, near_end),
            Some(Grip::Vertex(0))
        );
    }

    #[test]
    fn the_segment_distance_counts_beyond_the_segment_ends() {
        let a = Pos2::new(100.0, 100.0);
        let b = Pos2::new(400.0, 100.0);
        // Directly past the left end: the distance is to the end itself.
        assert_eq!(segment_distance(a, b, Pos2::new(90.0, 100.0)), 10.0);
        // Off the side, halfway: the perpendicular distance.
        assert_eq!(segment_distance(a, b, Pos2::new(250.0, 108.0)), 8.0);
    }

    #[test]
    fn every_grip_of_a_placed_contour_projects_inside_the_pane() {
        let mut camera = Camera::new([300.0, 300.0, 3000.0], 4000.0, 1.6).unwrap();
        camera.navigate([0.0, 0.0], [0.0, 0.0], 0.0).unwrap();
        let view = camera.view(1.6).unwrap();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(800.0));
        let (vertices, edges) = grips_screen(&square(), &view, rect, [0.0; 3]);
        assert_eq!(vertices.len(), 4, "every vertex gets a grip");
        assert_eq!(edges.len(), 4, "every edge gets a middle grip");
        for (i, pos) in &vertices {
            assert!(
                rect.contains(*pos),
                "vertex {i} projects outside the pane at {pos:?}"
            );
        }
    }

    #[test]
    fn local_point_round_trips_through_a_quarter_turn() {
        let mut contour = square();
        let half_root_two = std::f64::consts::FRAC_1_SQRT_2;
        contour.orientation_xyzw = [0.0, 0.0, half_root_two, half_root_two];
        let placed = contour.placed_points();
        for (authored, world) in contour.points.iter().zip(placed.iter()) {
            let local = contour
                .local_point(*world)
                .expect("a placed vertex maps back into the plane");
            for (axis, value) in local.iter().zip(authored.iter()) {
                assert!(
                    (axis - value).abs() < 1e-6,
                    "the local point of the placed vertex is the authored one: {local:?} vs {authored:?}"
                );
            }
        }
    }

    #[test]
    fn the_grips_draw_in_their_own_colours() {
        let [vertex, edge] = grip_colours();
        assert_eq!(vertex, BRAND);
        assert_eq!(edge, TEAL);
    }

    #[test]
    fn a_plate_drag_snaps_to_the_grid_in_its_own_plane() {
        use beamcraft_engine::query::pick::SnapKind;
        use beamcraft_engine::work_plane::WorkPlane;
        use beamcraft_model::grid::{DrawnGridLine, Grid, GridFamily};
        use beamcraft_model::id::ElementId;
        let Some(mut app) = super::super::tests::headless() else {
            return;
        };
        super::super::tests::deliver(&mut app, super::super::tests::refreshed(1));
        app.set_grids_shown(true);
        let id = |i| ElementId::parse(&format!("01990000-0000-7000-8000-00000000000{i}")).unwrap();
        let line = |i, start_mm, end_mm| {
            GridFamily::Drawn(vec![DrawnGridLine {
                axis_id: id(i),
                label: format!("L{i}"),
                start_mm,
                end_mm,
            }])
        };
        app.grid_scene.query_grids = vec![Grid {
            id: id(1),
            name: "Test grid".into(),
            translation_mm: [0.0; 2],
            orientation_zw: [0.0, 1.0],
            u: line(2, [80.0, -500.0], [80.0, 500.0]),
            v: line(3, [-500.0, 60.0], [500.0, 60.0]),
        }];
        for kind in SnapKind::ALL {
            app.selection
                .set_snap(kind, kind == SnapKind::GridIntersection);
        }
        let contour = square();
        let origin = app.view_origin();
        let view = Camera::aligned_to(
            WorkPlane::parallel("xy", 0.0).unwrap(),
            origin,
            1000.0,
            2000.0,
        )
        .unwrap()
        .view(1.0)
        .unwrap();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(500.0));
        let cursor = project(&[83.0, 64.0, 30.0], origin, &view, rect).unwrap();
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            assert_eq!(
                app.contour_snap_point(ui, &contour, &view, rect, origin, cursor),
                Some([70.0, 40.0])
            );
            app.selection.set_snap(SnapKind::GridIntersection, false);
            let [x, y] = app
                .contour_snap_point(ui, &contour, &view, rect, origin, cursor)
                .unwrap();
            assert!((x - 73.0).abs() < 0.01 && (y - 44.0).abs() < 0.01);
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn selecting_a_vertex_shows_its_properties_and_ctrl_m_moves_in_plane() {
        let Some(mut app) = super::super::tests::headless() else {
            return;
        };
        let mut contour = square();
        let half = std::f64::consts::FRAC_1_SQRT_2;
        contour.orientation_xyzw = [half, 0.0, 0.0, half];
        super::super::tests::select_plate_for_grip_test(&mut app, contour.clone());
        let view = Camera::new([20.0, 20.0, 50.0], 400.0, 1.0)
            .unwrap()
            .view(1.0)
            .unwrap();
        let ctx = egui::Context::default();
        let pane = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::splat(500.0));
        let vertex = project(&contour.placed_points()[0], [0.0; 3], &view, pane).unwrap();
        let destination = Pos2::new(vertex.x - 18.0, vertex.y + 23.0);
        let expected = drag_point(&contour, &view, pane, [0.0; 3], destination).unwrap();
        let mut time = 0.0;
        let mut frame = |app: &mut App, events| {
            time += 0.04;
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(600.0))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    app.selection_shortcuts(ui.ctx());
                    let response = ui.allocate_rect(pane, egui::Sense::click_and_drag());
                    app.contour_input(ui, &response, &view);
                },
            )
            .drop_without_applying_deltas();
        };
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for _ in 0..2 {
            frame(&mut app, Vec::new());
        }
        frame(
            &mut app,
            vec![egui::Event::PointerMoved(vertex), press(vertex, true)],
        );
        frame(&mut app, vec![press(vertex, false)]);
        assert_eq!(
            app.contour.corner.as_ref().map(|editor| editor.vertex),
            Some(0)
        );
        let panel_ctx = egui::Context::default();
        super::super::inter(&panel_ctx);
        let panel = panel_ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(800.0))),
                ..Default::default()
            },
            |ui| app.inspector(ui),
        );
        let labels: Vec<_> = panel
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        for label in [
            "Plate corner 0",
            "Corner treatment",
            "Shape",
            "Apply",
            "Reset",
        ] {
            assert!(labels.contains(&label), "missing {label} in {labels:?}");
        }
        assert!(!labels.contains(&"Section and material"));
        panel.drop_without_applying_deltas();
        let form = &mut app.contour.corner.as_mut().unwrap().form;
        form.mode = Some(CornerStyle::Chamfer);
        form.first_dimension = "3".into();
        assert!(matches!(
            app.corner_property_edit(),
            Some(ContourEdit::SetCorner {
                vertex: 0,
                treatment: Some(_)
            })
        ));
        app.reset_corner_properties();
        assert!(app.has_corner_properties());
        assert!(app.corner_property_edit().is_none());
        frame(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::M,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
        );
        assert!(app.contour.moving_vertex);
        assert!(app.two_point.is_none());
        frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(destination),
                press(destination, true),
            ],
        );
        frame(&mut app, vec![press(destination, false)]);
        let job = app.contour.job.as_ref().unwrap();
        let _ = job
            .result
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let edit = job.edit.clone();
        assert_eq!(
            edit,
            ContourEdit::MoveVertex {
                vertex: 0,
                to: expected
            }
        );
        app.contour.job = None;
        frame(
            &mut app,
            vec![egui::Event::PointerMoved(vertex), press(vertex, true)],
        );
        frame(&mut app, vec![egui::Event::PointerMoved(destination)]);
        assert!(app.contour.drag.is_some());
        frame(&mut app, vec![press(destination, false)]);
        let job = app.contour.job.as_ref().unwrap();
        let _ = job
            .result
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let drag_edit = job.edit.clone();
        assert_eq!(drag_edit, edit);
    }

    #[test]
    fn the_editor_opens_prefilled_from_the_present_treatment() {
        let mut contour = square();
        contour.corners = vec![steel::model::command::PlateCorner {
            vertex: 1,
            treatment: CornerTreatment::Chamfer {
                d1_mm: 90.0,
                d2_mm: 90.0,
            },
        }];
        let sharp = corner_editor("plate-a", &contour, 0);
        assert_eq!(sharp.form.mode, Some(CornerStyle::Sharp));
        assert_eq!(
            sharp.element, "plate-a",
            "the editor is bound to the selection"
        );
        let mut chamfer = corner_editor("plate-a", &contour, 1);
        assert_eq!(chamfer.form.mode, Some(CornerStyle::Chamfer));
        assert_eq!(chamfer.form.first_dimension, "90.0");
        assert_eq!(chamfer.form.next_edge, "90.0");
        assert_eq!(chamfer.form.treatment().unwrap(), contour.corner_of(1));
        let ctx = egui::Context::default();
        super::super::inter(&ctx);
        let panel = ctx.run_ui(egui::RawInput::default(), |ui| {
            chamfer.form.draw(ui, "Plate corner", true);
        });
        let labels: Vec<_> = panel
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert_eq!(labels.iter().filter(|&&text| text == "90.0").count(), 2);
        assert!(labels.iter().all(|label| !label.starts_with("Dz")));
        panel.drop_without_applying_deltas();
        // A vertex the contour does not name is sharp, not an error.
        assert_eq!(contour.corner_of(2), None);
    }

    #[test]
    fn changing_shape_reuses_dimensions_and_keeps_the_second_edge_after_apply() {
        let mut form = CornerForm::new(Some(Some(CornerTreatment::Chamfer {
            d1_mm: 90.0,
            d2_mm: 55.0,
        })));
        form.set_shape(Some(CornerStyle::Round));
        assert_eq!(
            form.treatment().unwrap(),
            Some(CornerTreatment::Round { radius_mm: 90.0 })
        );
        form.first_dimension = "120".into();
        let mut refreshed = CornerForm::new(Some(form.treatment().unwrap()));
        refreshed.retain_hidden_dimensions(&form);
        refreshed.set_shape(Some(CornerStyle::ArcPoint));
        refreshed.set_shape(Some(CornerStyle::Chamfer));
        assert_eq!(
            refreshed.treatment().unwrap(),
            Some(CornerTreatment::Chamfer {
                d1_mm: 120.0,
                d2_mm: 55.0,
            })
        );
    }

    #[test]
    fn a_radius_prefills_both_edges_when_the_corner_has_no_second_dimension() {
        let mut form = CornerForm::new(Some(Some(CornerTreatment::Round { radius_mm: 90.0 })));
        form.set_shape(Some(CornerStyle::Chamfer));
        assert_eq!(form.first_dimension, "90.0");
        assert_eq!(form.next_edge, "90.0");
        assert_eq!(
            form.treatment().unwrap(),
            Some(CornerTreatment::Chamfer {
                d1_mm: 90.0,
                d2_mm: 90.0,
            })
        );
    }

    #[test]
    fn apply_maps_the_fields_to_the_treatment_or_refuses() {
        let chamfer = CornerForm {
            mode: Some(CornerStyle::Chamfer),
            first_dimension: "80".into(),
            next_edge: String::new(),
        };
        assert_eq!(
            chamfer.treatment().unwrap(),
            Some(CornerTreatment::Chamfer {
                d1_mm: 80.0,
                d2_mm: 80.0
            }),
            "a straight cut with only the previous edge filled uses that distance on both edges"
        );
        let round = CornerForm {
            mode: Some(CornerStyle::Round),
            first_dimension: "25.5".into(),
            next_edge: String::new(),
        };
        assert_eq!(
            round.treatment().unwrap(),
            Some(CornerTreatment::Round { radius_mm: 25.5 })
        );
        let sharp = CornerForm {
            mode: Some(CornerStyle::Sharp),
            first_dimension: String::new(),
            next_edge: String::new(),
        };
        assert_eq!(sharp.treatment().unwrap(), None);
        let incomplete = CornerForm {
            first_dimension: String::new(),
            next_edge: "90".into(),
            ..chamfer.clone()
        };
        assert_eq!(incomplete.treatment(), Err(CornerInputError::Incomplete));
        let bad_number = CornerForm {
            first_dimension: "wide".into(),
            ..chamfer.clone()
        };
        assert_eq!(
            bad_number.treatment(),
            Err(CornerInputError::Invalid(
                "Previous edge must be a number.".into()
            ))
        );
        let bad_value = CornerForm {
            next_edge: "0".into(),
            ..chamfer
        };
        assert_eq!(
            bad_value.treatment(),
            Err(CornerInputError::Invalid(
                "Next edge must be positive.".into()
            ))
        );
    }
}
