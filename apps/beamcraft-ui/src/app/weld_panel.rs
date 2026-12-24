// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! The Weld bench picks two parts and makes a weld between them; a selected weld shows the same
//! form filled with its values. The line is found where the parts meet, or runs between two
//! picked points.

use super::App;
use super::bolt_panel::number;
use crate::command;
use crate::edit::{Ray, mm_text};
use crate::props::RevisionStamp;
use crate::tools::{MAX_TEXT, ToolError};
use beamcraft_commands::worker::{
    ChangedElement, NewWeld, WeldPatch, WeldPath, WeldRow, create_weld_at, update_weld_at, welds_at,
};
use beamcraft_host::control::Cancellation;
use beamcraft_model::id::ElementId;
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use steel::model::command::{WeldContour, WeldLocation, WeldSide, WeldType};

const TYPES: &[(WeldType, &str)] = &[(WeldType::Fillet, "Fillet"), (WeldType::Butt, "Butt")];
const LOCATIONS: &[(WeldLocation, &str)] = &[
    (WeldLocation::Workshop, "Workshop"),
    (WeldLocation::Site, "Site"),
];
const SIDES: &[(WeldSide, &str)] = &[
    (WeldSide::Arrow, "Arrow"),
    (WeldSide::Other, "Other"),
    (WeldSide::Both, "Both"),
];
const CONTOURS: &[(WeldContour, &str)] = &[
    (WeldContour::None, "None"),
    (WeldContour::Flush, "Flush"),
    (WeldContour::Concave, "Concave"),
    (WeldContour::Convex, "Convex"),
];
const NEW_LINES: &[(Line, &str)] = &[(Line::Auto, "Automatic"), (Line::Points, "By points")];
const LINES: &[(Line, &str)] = &[
    (Line::Auto, "Automatic"),
    (Line::Points, "By points"),
    (Line::None, "No line"),
];

/// Where the form takes the weld line from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Line {
    /// Where the two parts meet.
    #[default]
    Auto,
    /// Between points.
    Points,
    /// The weld has no line and no solid.
    None,
}

/// The typed fields of one weld.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Form {
    pub(crate) name: String,
    pub(crate) weld_type: WeldType,
    /// The fillet leg or the butt depth, as typed.
    pub(crate) size: String,
    /// The butt width, as typed.
    pub(crate) width: String,
    pub(crate) location: WeldLocation,
    pub(crate) side: WeldSide,
    pub(crate) line: Line,
    /// The points of the line as `X,Y,Z; X,Y,Z`.
    pub(crate) points: String,
    pub(crate) all_around: bool,
    pub(crate) contour: WeldContour,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            name: "Weld".into(),
            weld_type: WeldType::Fillet,
            size: "6".into(),
            width: "6".into(),
            location: WeldLocation::Workshop,
            // One side may face away from the viewer; both sides are always seen.
            side: WeldSide::Both,
            line: Line::Auto,
            points: String::new(),
            // Every line where the parts meet, as a stiffener between flanges needs.
            all_around: true,
            contour: WeldContour::None,
        }
    }
}

impl From<&WeldRow> for Form {
    fn from(weld: &WeldRow) -> Self {
        let (line, points) = match &weld.path {
            WeldPath::None => (Line::None, String::new()),
            WeldPath::Contact => (Line::Auto, String::new()),
            WeldPath::Points(points) => (Line::Points, points_text(points)),
        };
        Self {
            name: weld.name.clone(),
            weld_type: weld.weld_type,
            size: mm_text(weld.size_mm),
            width: weld.width_mm.map_or_else(|| Self::default().width, mm_text),
            location: weld.location,
            side: weld.side,
            line,
            points,
            all_around: weld.all_around,
            contour: weld.contour,
        }
    }
}

fn points_text(points: &[[f64; 3]]) -> String {
    points
        .iter()
        .map(|point| point.map(mm_text).join(","))
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_points(text: &str) -> Result<Vec<[f64; 3]>, String> {
    let points = text
        .split(';')
        .map(str::trim)
        .filter(|point| !point.is_empty())
        .map(|point| {
            let values = point
                .split(',')
                .map(|value| number("Points", value))
                .collect::<Result<Vec<_>, _>>()?;
            <[f64; 3]>::try_from(values).map_err(|_| "Points: enter X,Y,Z; X,Y,Z".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if points.len() < 2 {
        return Err("Points: a line needs at least two points".into());
    }
    Ok(points)
}

impl Form {
    fn checked_name(&self) -> Result<String, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Name: enter a label for the weld".into());
        }
        if name.len() > MAX_TEXT {
            return Err(format!("Name: at most {MAX_TEXT} bytes"));
        }
        Ok(name.to_owned())
    }

    fn size_mm(&self) -> Result<f64, String> {
        number(size_label(self.weld_type), &self.size)
    }

    fn width_mm(&self) -> Result<Option<f64>, String> {
        match self.weld_type {
            WeldType::Fillet => Ok(None),
            WeldType::Butt => number("Width, mm", &self.width).map(Some),
        }
    }

    fn path(&self) -> Result<WeldPath, String> {
        Ok(match self.line {
            Line::Auto => WeldPath::Contact,
            Line::Points => WeldPath::Points(parse_points(&self.points)?),
            Line::None => WeldPath::None,
        })
    }

    /// The fields that differ from `stored`; `None` when nothing does.
    fn patch(
        &self,
        stored: &Self,
        target: ElementId,
        store: &Path,
        actor: Option<&str>,
    ) -> Result<Option<WeldPatch>, String> {
        let new_type = self.weld_type != stored.weld_type;
        let new_width =
            self.weld_type == WeldType::Butt && (new_type || self.width != stored.width);
        let new_path =
            self.line != stored.line || (self.line == Line::Points && self.points != stored.points);
        // The flag and the contour belong to the line and go with it.
        let has_line = self.line != Line::None;
        let mut patch = empty_patch(target, store, actor);
        if self.name.trim() != stored.name {
            patch.name = Some(self.checked_name()?);
        }
        patch.weld_type = new_type.then_some(self.weld_type);
        if self.size != stored.size {
            patch.size_mm = Some(self.size_mm()?);
        }
        if new_width {
            patch.width_mm = self.width_mm()?;
        }
        patch.location = (self.location != stored.location).then_some(self.location);
        patch.side = (self.side != stored.side).then_some(self.side);
        if new_path {
            patch.path = Some(self.path()?);
        }
        patch.all_around =
            (has_line && self.all_around != stored.all_around).then_some(self.all_around);
        patch.contour = (has_line && self.contour != stored.contour).then_some(self.contour);
        Ok((patch != empty_patch(target, store, actor)).then_some(patch))
    }

    fn rows(&mut self, ui: &mut egui::Ui, lines: &[(Line, &str)], picks_points: bool) {
        use crate::kit;
        kit::section(ui, "weld", "Weld", true, |ui| {
            kit::prop_text(ui, "Name", &mut self.name);
            kit::prop_choice(ui, "weld-type", "Type", &mut self.weld_type, TYPES);
            kit::prop_text(ui, size_label(self.weld_type), &mut self.size);
            if self.weld_type == WeldType::Butt {
                kit::prop_text(ui, "Width, mm", &mut self.width);
            }
            kit::prop_choice(
                ui,
                "weld-location",
                "Location",
                &mut self.location,
                LOCATIONS,
            );
        });
        kit::section(ui, "weld", "Line", true, |ui| {
            kit::mark_next_tooltip(
                ui,
                "Automatic runs where the parts meet and follows them; By points runs between \
                 the points you give.",
            );
            let before = self.line;
            kit::prop_choice(ui, "weld-line", "Line", &mut self.line, lines);
            if self.line != before {
                // Automatic starts on every contact; for points it is only a symbol mark.
                self.all_around = self.line == Line::Auto;
            }
            if self.line == Line::Points && !picks_points {
                kit::mark_next_tooltip(ui, "Points of the line in mm: X,Y,Z; X,Y,Z");
                kit::prop_text(ui, "Points, mm", &mut self.points);
            }
            match self.line {
                Line::Auto => {
                    kit::mark_next_tooltip(
                        ui,
                        "Welds every line where the parts meet. Off: only the sides you choose.",
                    );
                    kit::prop_check(ui, "All contacts", &mut self.all_around);
                }
                Line::Points => {
                    kit::mark_next_tooltip(ui, "The all-around mark of the weld symbol.");
                    kit::prop_check(ui, "All around", &mut self.all_around);
                }
                Line::None => {}
            }
            // A weld on every contact has no side to choose.
            if self.line != Line::Auto || !self.all_around {
                kit::mark_next_tooltip(
                    ui,
                    "Arrow is the side of the longest line where the parts meet; Other is the \
                     opposite side.",
                );
                kit::prop_choice(ui, "weld-side", "Side", &mut self.side, SIDES);
            }
            if self.line != Line::None {
                kit::prop_choice(ui, "weld-contour", "Contour", &mut self.contour, CONTOURS);
            }
        });
    }
}

const fn size_label(weld_type: WeldType) -> &'static str {
    match weld_type {
        WeldType::Fillet => "Size, mm",
        WeldType::Butt => "Depth, mm",
    }
}

fn empty_patch(target: ElementId, store: &Path, actor: Option<&str>) -> WeldPatch {
    WeldPatch {
        store: store.to_owned(),
        actor: actor.map(str::to_owned),
        target,
        name: None,
        weld_type: None,
        size_mm: None,
        width_mm: None,
        location: None,
        side: None,
        path: None,
        all_around: None,
        contour: None,
    }
}

/// The form of the selected weld, beside the values it was filled with.
pub(crate) struct Edit {
    pub(crate) id: String,
    base: Option<RevisionStamp>,
    stored: Form,
    pub(crate) form: Form,
}

/// What a running command does, for its outcome note.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Create,
    Update,
}

type Listing = (Vec<WeldRow>, Option<RevisionStamp>);

/// The weld tool's state between frames; everything else is on [`App`].
#[derive(Default)]
pub(crate) struct Panel {
    /// The part the first click picked, as the engine reported its id.
    pub(crate) main: Option<String>,
    /// The part the second click picked.
    pub(crate) secondary: Option<String>,
    /// The first point of a line by points.
    pub(crate) point1: Option<[f64; 3]>,
    /// The fields of the next weld.
    pub(crate) form: Form,
    /// The selected weld.
    pub(crate) edit: Option<Edit>,
    /// The welds of the last listing.
    pub(crate) list: Vec<WeldRow>,
    list_base: Option<RevisionStamp>,
    list_job: Option<Receiver<Result<Listing, ToolError>>>,
    /// The model changed while the listing ran: it is read once more.
    list_again: bool,
    /// The outline of the picked parts, cached by the parts and the snapshot token.
    highlight: (String, Vec<[[f64; 3]; 2]>),
    job: Option<(Job, Receiver<Result<ChangedElement, ToolError>>)>,
    /// The last outcome, shown in the status bar or under the properties.
    pub(crate) note: Option<Result<String, String>>,
}

impl Panel {
    pub(super) fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// The weld of this identity in the last listing.
    pub(super) fn weld(&self, id: ElementId) -> Option<&WeldRow> {
        self.list.iter().find(|weld| weld.id == id)
    }

    /// Forgets the picks; the form keeps its values.
    pub(super) fn clear_placement(&mut self) {
        self.main = None;
        self.secondary = None;
        self.point1 = None;
    }

    fn prepare(
        &self,
        points: Option<[[f64; 3]; 2]>,
        store: &Path,
        actor: Option<&str>,
    ) -> Result<NewWeld, String> {
        let form = &self.form;
        let (Some(main), Some(secondary)) = (self.main.as_deref(), self.secondary.as_deref())
        else {
            return Err("Pick the main part, then the secondary part, in the model view.".into());
        };
        let path = match (form.line, points) {
            (Line::Points, Some(points)) => WeldPath::Points(points.to_vec()),
            (Line::Points, None) => {
                return Err("Pick the two points of the weld line in the model view.".into());
            }
            _ => form.path()?,
        };
        Ok(NewWeld {
            store: store.to_owned(),
            actor: actor.map(str::to_owned),
            name: form.checked_name()?,
            main: ElementId::parse(main).map_err(|error| error.to_string())?,
            secondary: ElementId::parse(secondary).map_err(|error| error.to_string())?,
            weld_type: form.weld_type,
            size_mm: form.size_mm()?,
            width_mm: form.width_mm()?,
            location: form.location,
            side: form.side,
            path,
            all_around: form.all_around,
            contour: form.contour,
        })
    }
}

impl App {
    /// Whether the next click gives a point of the weld line.
    pub(super) fn weld_picking_point(&self) -> bool {
        self.bench == super::workbench::Bench::Weld
            && self.weld.form.line == Line::Points
            && self.weld.main.is_some()
            && self.weld.secondary.is_some()
            && !self.weld.busy()
    }

    /// Resolves a click of the weld tool: the main part, the secondary part, then for a line by
    /// points its two ends.
    pub(crate) fn weld_click(&mut self, ray: Ray) {
        if self.other_command_running() {
            return;
        }
        if self.weld_picking_point() {
            let accepted = self
                .creation_point(ray, false)
                .map_err(|error| error.to_string())
                .and_then(|point| self.accept_weld_point(point).map_err(str::to_owned));
            if let Err(message) = accepted {
                self.weld.note = Some(Err(message));
            }
            return;
        }
        match self.pick_part(ray) {
            Ok(Some(id)) => {
                if self.weld.main.as_deref() == Some(id.as_str()) {
                    self.weld.note = Some(Err(
                        "Already picked; pick a different part for the other side.".into(),
                    ));
                    return;
                }
                self.weld.note = None;
                if self.weld.main.is_none() {
                    self.weld.main = Some(id);
                    return;
                }
                self.weld.secondary = Some(id);
                // Both parts are all a weld with a found line needs: it is made at once.
                if self.weld.form.line != Line::Points {
                    self.start_weld_commit(None);
                }
            }
            Ok(None) => {
                self.weld.note = Some(Err("No part was hit; aim at a model face.".into()));
            }
            Err(error) => self.weld.note = Some(Err(error.to_string())),
        }
    }

    /// Takes a snapped or typed point of the weld line; the second one makes the weld.
    pub(super) fn accept_weld_point(&mut self, point: [f64; 3]) -> Result<(), &'static str> {
        let first = self.weld.point1;
        if first.is_some_and(|first| first.iter().zip(point).all(|(a, b)| (a - b).abs() <= 1e-9)) {
            return Err("The points coincide; pick a different spot.");
        }
        self.ctrl_reference = None;
        self.distance_input.clear();
        self.distance_aim = None;
        self.tool_note = None;
        self.weld.note = None;
        match first {
            None => self.weld.point1 = Some(point),
            Some(first) => self.start_weld_commit(Some([first, point])),
        }
        Ok(())
    }

    /// What the weld tool waits for next, for the status bar.
    pub(crate) fn weld_prompt(&self) -> &'static str {
        let by_points = self.weld.form.line == Line::Points;
        match (&self.weld.main, &self.weld.secondary, self.weld.point1) {
            (None, _, _) => "Click the main part.",
            (_, None, _) if by_points => "Click the secondary part.",
            (_, None, _) => "Click the secondary part: the weld is made at once.",
            (_, _, None) if by_points => "Click the start of the weld line.",
            (_, _, Some(_)) if by_points => "Click the end of the weld line.",
            _ => "Click another secondary part, or Clear picks to start again.",
        }
    }

    /// Outlines the picked parts on the pane, as a selection is outlined.
    pub(super) fn paint_weld_parts(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        view: &crate::camera::View,
    ) {
        let ids: Vec<&String> = self.weld.main.iter().chain(&self.weld.secondary).collect();
        let Some(loaded) = self.loaded.as_ref().filter(|_| !ids.is_empty()) else {
            return;
        };
        let mut key = loaded.snapshot.token().as_str().to_owned();
        for id in &ids {
            key.push('|');
            key.push_str(id);
        }
        if self.weld.highlight.0 != key {
            let edges = ids
                .iter()
                .flat_map(|id| super::work_area::selection_edges(&loaded.snapshot, id))
                .collect();
            self.weld.highlight = (key, edges);
        }
        super::draw_selection(
            &ui.painter_at(rect),
            rect,
            view,
            loaded.summary.origin_mm,
            &self.weld.highlight.1,
            None,
        );
    }

    /// Makes the weld of the picked parts, and of the two picked points for a line by points.
    pub(crate) fn start_weld_commit(&mut self, points: Option<[[f64; 3]; 2]>) {
        let request = self
            .weld
            .prepare(points, &self.source.store, self.source.actor.as_deref());
        match request {
            Ok(request) => self.start_weld_job(Job::Create, move |worker, control| {
                Ok(create_weld_at(worker, request, control)?)
            }),
            Err(message) => self.weld.note = Some(Err(message)),
        }
    }

    /// Writes the changed fields of the selected weld as one edit.
    pub(crate) fn start_weld_update(&mut self) {
        let Some(edit) = &self.weld.edit else {
            return;
        };
        let request = ElementId::parse(&edit.id)
            .map_err(|error| error.to_string())
            .and_then(|id| {
                edit.form.patch(
                    &edit.stored,
                    id,
                    &self.source.store,
                    self.source.actor.as_deref(),
                )
            });
        match request {
            Ok(Some(request)) => self.start_weld_job(Job::Update, move |worker, control| {
                Ok(update_weld_at(worker, request, control)?)
            }),
            Ok(None) => self.weld.note = Some(Err("Nothing is changed.".into())),
            Err(message) => self.weld.note = Some(Err(message)),
        }
    }

    /// Derives the line of the selected weld again from the parts as they are now.
    fn start_weld_refresh(&mut self, id: ElementId) {
        let mut request = empty_patch(id, &self.source.store, self.source.actor.as_deref());
        request.path = Some(WeldPath::Contact);
        self.start_weld_job(Job::Update, move |worker, control| {
            Ok(update_weld_at(worker, request, control)?)
        });
    }

    fn start_weld_job(
        &mut self,
        job: Job,
        run: impl FnOnce(&Path, &beamcraft_host::control::Control) -> Result<ChangedElement, ToolError>
        + Send
        + 'static,
    ) {
        if self.source.read_only() {
            return;
        }
        if self.other_command_running() {
            self.weld.note = Some(Err(
                "another command is running; wait for it to finish.".into()
            ));
            return;
        }
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-weld-write".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    run(&worker, &control)
                })();
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.weld.job = Some((job, rx));
                self.weld.note = None;
            }
            Err(_) => self.weld.note = Some(Err("The weld command could not be started.".into())),
        }
    }

    /// Starts the listing of the welds when none is running.
    pub(crate) fn weld_load(&mut self) {
        if self.source.read_only() {
            return;
        }
        if self.weld.list_job.is_some() {
            self.weld.list_again = true;
            return;
        }
        self.weld.list_again = false;
        let store = self.source.store.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-welds".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let listing = welds_at(&worker, store, &control)?;
                    Ok((listing.welds, listing.revision.map(Into::into)))
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.weld.list_job = Some(rx);
        }
    }

    /// True when the listing shows the head the window knows.
    pub(super) fn welds_current(&self) -> bool {
        self.props.head_stamp().is_some() && self.weld.list_base.as_ref() == self.props.head_stamp()
    }

    fn poll_weld_list(&mut self) {
        let Some(rx) = &self.weld.list_job else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(ToolError::local(
                "BACKEND_UNAVAILABLE",
                "The weld listing ended without a result.",
            )),
        };
        self.weld.list_job = None;
        match result {
            Ok((welds, base)) => {
                self.weld.list = welds;
                if self.props.head_stamp().is_none() {
                    self.props.observe_head(base.clone());
                }
                self.weld.list_base = base;
                // A weld selected before its listing arrived takes its kind and name now.
                let named = self
                    .editor
                    .selected()
                    .filter(|info| info.kind != "weld")
                    .and_then(|info| ElementId::parse(&info.id).ok())
                    .and_then(|id| self.weld.weld(id))
                    .map(|weld| (weld.id.to_string(), weld.name.clone()));
                if let Some((id, name)) = named {
                    self.editor.select_kind(id, "weld", name);
                }
            }
            // The model moved while the listing ran, as it does under every edit: not an
            // outcome to tell, only a listing to read again.
            Err(error) if error.code == "BASE_REVISION_MISMATCH" => self.weld.list_again = true,
            Err(error) => self.weld.note = Some(Err(error.to_string())),
        }
        if self.weld.list_again {
            self.weld_load();
        }
    }

    /// Drains the listing and the running command; a success reloads the model the view shows.
    pub(crate) fn poll_weld(&mut self) {
        self.poll_weld_list();
        let Some((job, rx)) = &self.weld.job else {
            return;
        };
        let job = *job;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(ToolError::local(
                "OUTCOME_UNKNOWN",
                "The weld command ended without a result.",
            )),
        };
        self.weld.job = None;
        match result {
            Ok(changed) => {
                self.weld.note = Some(Ok(match job {
                    Job::Create => {
                        self.weld.clear_placement();
                        "Created weld. Pick the next pair, or press Esc to finish.".into()
                    }
                    Job::Update => "Updated weld.".into(),
                }));
                self.props.observe_head(Some(changed.revision.into()));
                self.weld_load();
                self.keep_camera = true;
                self.reload();
            }
            Err(error) => {
                if error.code == "OUTCOME_UNKNOWN" {
                    self.reload();
                }
                // The next click picks again what the refused command took.
                if job == Job::Create {
                    if self.weld.form.line == Line::Points {
                        self.weld.point1 = None;
                    } else {
                        self.weld.secondary = None;
                    }
                }
                self.weld.note = Some(Err(error.to_string()));
            }
        }
    }

    /// The action bar of the Weld bench.
    pub(crate) fn weld_actions(&mut self, ui: &mut egui::Ui) {
        let busy = self.other_command_running();
        let picked = self.weld.main.is_some();
        ui.horizontal(|ui| {
            if crate::theme::button(
                ui,
                crate::theme::Kind::Secondary,
                "Clear picks",
                picked && !busy,
            )
            .clicked()
            {
                self.weld.clear_placement();
                self.weld.note = None;
            }
            if crate::theme::button(ui, crate::theme::Kind::Secondary, "Cancel", !busy).clicked() {
                self.set_bench(super::workbench::Bench::Select);
            }
        });
    }

    /// The form of the Weld bench. Its outcome is told in the status bar (`App::status_note`).
    pub(crate) fn weld_panel(&mut self, ui: &mut egui::Ui) {
        use crate::kit;
        ui.set_max_width(ui.available_width());
        kit::type_box(ui, crate::theme::Icon::Weld, "Weld");
        let label = |id: &Option<String>| id.as_deref().map(|id| self.part_label(id));
        let (main, secondary) = (label(&self.weld.main), label(&self.weld.secondary));
        kit::section(ui, "weld", "Parts", true, |ui| {
            kit::prop_info(ui, "Main part", main.as_deref(), "Click a part");
            kit::prop_info(ui, "Secondary part", secondary.as_deref(), "Click a part");
        });
        self.weld.form.rows(ui, NEW_LINES, true);
    }

    /// The properties of one selected weld.
    pub(super) fn weld_properties(&mut self, ui: &mut egui::Ui, id: &str) {
        use crate::kit;
        if !self.welds_current() {
            if !self.other_command_running() {
                self.weld_load();
            }
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the weld…");
            });
            return;
        }
        let Some(weld) = ElementId::parse(id)
            .ok()
            .and_then(|id| self.weld.weld(id))
            .cloned()
        else {
            ui.label("The weld is no longer in the model.");
            return;
        };
        let same = self.weld.edit.as_ref().filter(|edit| edit.id == id);
        if same.is_none_or(|edit| edit.base != self.weld.list_base) {
            if same.is_none() {
                self.weld.note = None;
            }
            let form = Form::from(&weld);
            self.weld.edit = Some(Edit {
                id: id.to_owned(),
                base: self.weld.list_base.clone(),
                stored: form.clone(),
                form,
            });
        }
        kit::type_box(ui, crate::theme::Icon::Weld, "Weld");
        let mut select = None;
        let mut refresh = false;
        kit::section(ui, "weld", "Parts", true, |ui| {
            for (title, part) in [
                ("Main part", weld.main.to_string()),
                ("Secondary part", weld.secondary.to_string()),
            ] {
                if kit::prop_button(ui, title, &self.part_label(&part)) {
                    select = Some(part);
                }
            }
            match weld.path {
                WeldPath::None => {}
                WeldPath::Contact if weld.length_mm <= 0.0 => {
                    kit::prop_info(ui, "Length, mm", None, "The parts do not meet");
                }
                _ => kit::prop_info(ui, "Length, mm", Some(&mm_text(weld.length_mm)), ""),
            }
            if weld.path == WeldPath::Contact {
                kit::mark_next_tooltip(
                    ui,
                    "Finds the line again from the parts as they are now, for example after a \
                     cut or a hole.",
                );
                refresh = kit::prop_button(ui, "", "Update line");
            }
        });
        if let Some(edit) = &mut self.weld.edit {
            edit.form.rows(ui, LINES, false);
        }
        if refresh {
            self.start_weld_refresh(weld.id);
        }
        if let Some(part) = select {
            self.editor.select_id(part);
            self.refresh_selection();
        }
    }

    /// Keeps Apply and the last outcome visible while the weld's fields scroll.
    pub(super) fn weld_property_actions(&mut self, ui: &mut egui::Ui, id: &str) {
        let current = self.welds_current();
        let changed = self.weld.edit.as_ref().is_some_and(|edit| {
            current && edit.id == id && edit.base == self.weld.list_base && edit.form != edit.stored
        });
        let ready = changed && !self.other_command_running();
        // The outcome stands beside the button, so the button never moves under the pointer.
        ui.horizontal(|ui| {
            if crate::theme::button(ui, crate::theme::Kind::Primary, "Apply", ready).clicked() {
                self.start_weld_update();
            }
            let (message, colour) = match &self.weld.note {
                Some(Err(message)) => (message, super::RED),
                Some(Ok(message)) => (message, ui.visuals().text_color()),
                None => return,
            };
            ui.add(egui::Label::new(egui::RichText::new(message).color(colour)).wrap());
        });
    }

    /// Selects a weld and opens its properties on the Select bench.
    pub(super) fn select_weld(&mut self, id: &str, name: &str) {
        self.select_connection(id, "weld", name);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const ID: &str = "019a7bf0-0000-7000-8000-0000009100f1";

    #[test]
    fn a_listing_overtaken_by_an_edit_is_read_again_and_tells_nothing() {
        let Some(mut app) = super::super::tests::headless() else {
            return;
        };
        let overtaken = || ToolError::local("BASE_REVISION_MISMATCH", "the model changed");
        let (tx, rx) = channel();
        tx.send(Err(overtaken())).unwrap();
        app.weld.list_job = Some(rx);
        app.weld.note = Some(Ok("Created weld.".into()));
        app.poll_weld();
        assert_eq!(app.weld.note, Some(Ok("Created weld.".into())));
        assert!(app.weld.list_job.is_some(), "the welds are read again");

        let (tx, rx) = channel();
        tx.send(Err(overtaken())).unwrap();
        app.bolt.groups_job = Some(rx);
        app.bolt.note = Some(Ok("Created bolts.".into()));
        app.poll_bolt();
        assert_eq!(app.bolt.note, Some(Ok("Created bolts.".into())));
        assert!(app.bolt.groups_job.is_some(), "the groups are read again");
    }

    fn patch(edit: impl FnOnce(&mut Form)) -> Result<Option<WeldPatch>, String> {
        let stored = Form::default();
        let mut form = stored.clone();
        edit(&mut form);
        form.patch(
            &stored,
            ElementId::parse(ID).unwrap(),
            Path::new("/store"),
            None,
        )
    }

    #[test]
    fn only_the_changed_fields_reach_the_command() {
        assert_eq!(patch(|_| {}).unwrap(), None);
        let expected = |fill: fn(&mut WeldPatch)| {
            let mut patch = empty_patch(ElementId::parse(ID).unwrap(), Path::new("/store"), None);
            fill(&mut patch);
            Some(patch)
        };
        assert_eq!(
            patch(|form| form.size = "8".into()).unwrap(),
            expected(|p| p.size_mm = Some(8.0))
        );
        // A butt weld needs a width, so the change of type carries it.
        assert_eq!(
            patch(|form| form.weld_type = WeldType::Butt).unwrap(),
            expected(|p| {
                p.weld_type = Some(WeldType::Butt);
                p.width_mm = Some(6.0);
            })
        );
        // The symbol goes with the line.
        assert_eq!(
            patch(|form| {
                form.line = Line::None;
                form.all_around = true;
            })
            .unwrap(),
            expected(|p| p.path = Some(WeldPath::None))
        );
    }

    #[test]
    fn a_malformed_field_is_refused_before_the_command() {
        for (edit, field) in [
            ((|form| form.size = "six".into()) as fn(&mut Form), "Size"),
            (|form| form.name = " ".into(), "Name"),
            (|form| form.line = Line::Points, "Points"),
            (
                |form| {
                    form.line = Line::Points;
                    form.points = "0,0; 1,1".into();
                },
                "Points",
            ),
        ] {
            let message = patch(edit).unwrap_err();
            assert!(message.starts_with(field), "{message}");
        }
    }

    #[test]
    fn points_read_back_as_they_are_shown() {
        let points = vec![[0.0, -1.5, 20.0], [300.0, 0.25, 20.0]];
        let text = points_text(&points);
        assert_eq!(text, "0,-1.5,20; 300,0.25,20");
        assert_eq!(parse_points(&text).unwrap(), points);
    }
}
