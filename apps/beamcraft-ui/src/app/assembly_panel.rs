// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! The Assemblies bench lists and edits assemblies through the model worker.

use super::App;
use crate::command;
use crate::edit::{Ray, pick_in};
use crate::tools::{MAX_TEXT, ToolError};
use beamcraft_commands::assembly::{AssemblyView, Edit};
use beamcraft_commands::worker::EditAssembly;
use beamcraft_host::control::Cancellation;
use beamcraft_model::id::ElementId;
use std::collections::BTreeSet;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// One assembly displayed by the bench.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssemblyRow {
    /// Assembly identity (UUIDv7).
    pub(crate) id: String,
    /// User label (`bim:name`).
    pub(crate) name: String,
    /// Parent assembly when nested (`part_of`).
    pub(crate) parent: Option<String>,
    /// Main part identity (`main`).
    pub(crate) main: Option<String>,
    /// Direct member part identities (`parts`).
    pub(crate) parts: Vec<String>,
}

impl From<AssemblyView> for AssemblyRow {
    fn from(row: AssemblyView) -> Self {
        Self {
            id: row.id.to_string(),
            name: row.name,
            parent: row.parent.map(|id| id.to_string()),
            main: row.main.map(|id| id.to_string()),
            parts: row.parts.into_iter().map(|id| id.to_string()).collect(),
        }
    }
}

/// The name field of the assembly properties, against the name in the model.
struct NameEdit {
    id: String,
    stored: String,
    text: String,
}

/// State of the Assemblies bench between frames.
pub(crate) struct Panel {
    /// Name for a newly created assembly.
    pub(crate) name: String,
    /// The first picked part: the main part of a new assembly, or the one `Set main` names.
    pub(crate) main_part: Option<String>,
    /// The other picked parts.
    pub(crate) parts: Vec<String>,
    /// Selected existing assembly identity in the model list.
    pub(crate) selected_assembly: Option<String>,
    /// Assemblies loaded from the store head.
    pub(crate) list: Vec<AssemblyRow>,
    /// The assembly selected as a whole: its own properties are shown while its parts, and
    /// nothing else, are the selection.
    pub(crate) shown: Option<String>,
    /// The name being edited in the properties of the shown assembly.
    name_edit: Option<NameEdit>,
    pub(super) list_job: Option<Receiver<Result<Vec<AssemblyRow>, ToolError>>>,
    pub(super) commit_job: Option<Receiver<Result<String, ToolError>>>,
    /// Last outcome or refusal message.
    pub(crate) note: Option<Result<String, String>>,
}

impl Panel {
    pub(super) fn empty() -> Self {
        Self {
            name: "Assembly 1".into(),
            main_part: None,
            parts: Vec::new(),
            selected_assembly: None,
            list: Vec::new(),
            shown: None,
            name_edit: None,
            list_job: None,
            commit_job: None,
            note: None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.commit_job.is_some()
    }

    pub(crate) fn clear_picks(&mut self) {
        self.main_part = None;
        self.parts.clear();
    }

    /// Every picked part, the main pick first.
    pub(crate) fn picked(&self) -> Vec<String> {
        self.main_part
            .iter()
            .chain(self.parts.iter())
            .cloned()
            .collect()
    }

    /// Picks a part: the first pick is the main part, a later one toggles as a secondary part.
    pub(crate) fn pick(&mut self, id: String) {
        if self.main_part.is_none() {
            self.main_part = Some(id);
        } else if self.main_part.as_deref() != Some(id.as_str()) {
            if let Some(pos) = self.parts.iter().position(|p| p == &id) {
                self.parts.remove(pos);
            } else {
                self.parts.push(id);
            }
        }
    }

    /// Replaces the picks with a selection: its first part is the main pick.
    pub(crate) fn pick_selection(&mut self, ids: &[String]) {
        self.clear_picks();
        for id in ids {
            self.pick(id.clone());
        }
    }
}

fn assembly_id(text: &str) -> Result<ElementId, String> {
    ElementId::parse(text.trim()).map_err(|error| error.to_string())
}

/// The edits that make a new assembly of the picked parts: create it, attach the main part and
/// name it main, then attach the others. One gesture, one revision.
pub(crate) fn plan_create(
    id: ElementId,
    name: &str,
    main: Option<&str>,
    others: &[String],
) -> Result<Vec<Edit>, String> {
    let mut steps = vec![Edit::Create {
        id,
        name: name.to_owned(),
    }];
    if let Some(main) = main {
        let part = assembly_id(main)?;
        steps.push(Edit::Attach { assembly: id, part });
        steps.push(Edit::SetMain { assembly: id, part });
    }
    for other in others {
        steps.push(Edit::Attach {
            assembly: id,
            part: assembly_id(other)?,
        });
    }
    Ok(steps)
}

/// The edits that attach the picked parts that are not members of `row` yet.
pub(crate) fn plan_add(row: &AssemblyRow, picked: &[String]) -> Result<Vec<Edit>, String> {
    let assembly = assembly_id(&row.id)?;
    let mut steps = Vec::new();
    for id in picked {
        if row.parts.contains(id) || id == &row.id {
            continue;
        }
        steps.push(Edit::Attach {
            assembly,
            part: assembly_id(id)?,
        });
    }
    if steps.is_empty() {
        return Err("The picked parts are in this assembly already.".into());
    }
    Ok(steps)
}

/// Nesting walked up from a part before it is given up; the engine refuses cycles, so a longer
/// chain is only a damaged listing.
const MAX_CHAIN: usize = 64;

/// The assembly whose direct member `element` is, in `list`.
fn owner_of<'a>(list: &'a [AssemblyRow], element: &str) -> Option<&'a AssemblyRow> {
    list.iter()
        .find(|row| row.parts.iter().any(|p| p == element))
}

/// The direct member of `row` that holds `element`: the element itself, or the sub-assembly of
/// `row` it sits in at any depth.
pub(crate) fn member_holding(
    list: &[AssemblyRow],
    row: &AssemblyRow,
    element: &str,
) -> Option<String> {
    let mut current = element.to_owned();
    for _ in 0..MAX_CHAIN {
        let owner = owner_of(list, &current)?;
        if owner.id == row.id {
            return Some(current);
        }
        current.clone_from(&owner.id);
    }
    None
}

/// The topmost assembly that holds `element`, if any.
pub(crate) fn top_assembly_of<'a>(
    list: &'a [AssemblyRow],
    element: &str,
) -> Option<&'a AssemblyRow> {
    let mut top = owner_of(list, element)?;
    for _ in 0..MAX_CHAIN {
        match owner_of(list, &top.id) {
            Some(parent) => top = parent,
            None => return Some(top),
        }
    }
    None
}

/// The parts of `row` and of its sub-assemblies at any depth, main parts first: what selecting
/// the assembly selects in the view.
pub(crate) fn leaf_parts(list: &[AssemblyRow], row: &AssemblyRow) -> Vec<String> {
    let mut parts = Vec::new();
    let mut stack = vec![(row, 0usize)];
    while let Some((current, depth)) = stack.pop() {
        for member in members_in_order(current) {
            match list.iter().find(|a| &a.id == member) {
                Some(sub) if depth < MAX_CHAIN => stack.push((sub, depth.saturating_add(1))),
                Some(_) => {}
                None => {
                    if !parts.contains(member) {
                        parts.push(member.clone());
                    }
                }
            }
        }
    }
    parts
}

/// The edits that take the picked parts out of `row`. A pick inside a sub-assembly takes that
/// whole sub-assembly out, so it stays an assembly of its own. When the main part goes and
/// others stay, the first remaining member becomes main first; when every member goes, the
/// assembly is exploded. The second value says what happened, for the note.
pub(crate) fn plan_remove(
    list: &[AssemblyRow],
    row: &AssemblyRow,
    picked: &[String],
) -> Result<(Vec<Edit>, String), String> {
    let assembly = assembly_id(&row.id)?;
    let mut removed: Vec<String> = Vec::new();
    for pick in picked {
        let member = if row.parts.contains(pick) {
            Some(pick.clone())
        } else {
            member_holding(list, row, pick)
        };
        if let Some(member) = member
            && !removed.contains(&member)
        {
            removed.push(member);
        }
    }
    if removed.is_empty() {
        return Err("None of the picked parts is in this assembly.".into());
    }
    let remaining: Vec<&String> = row.parts.iter().filter(|p| !removed.contains(p)).collect();
    let Some(first_left) = remaining.first() else {
        return Ok((
            vec![Edit::Explode { id: assembly }],
            format!(
                "Assembly \"{}\" had no other part, so it was exploded.",
                row.name
            ),
        ));
    };
    let mut steps = Vec::new();
    let mut note = format!("{} member(s) removed from \"{}\".", removed.len(), row.name);
    if row.main.as_ref().is_some_and(|main| removed.contains(main)) {
        steps.push(Edit::SetMain {
            assembly,
            part: assembly_id(first_left)?,
        });
        note.push_str(" The main part went, so another member is main now.");
    }
    for part in &removed {
        steps.push(Edit::Detach {
            part: assembly_id(part)?,
        });
    }
    Ok((steps, note))
}

/// The edits that nest the assembly of the first pick in `row` as a sub-assembly: the topmost
/// assembly that holds the pick is attached to `row` whole.
pub(crate) fn plan_add_sub(
    list: &[AssemblyRow],
    row: &AssemblyRow,
    pick: &str,
) -> Result<(Vec<Edit>, String), String> {
    let Some(sub) = top_assembly_of(list, pick) else {
        return Err("The picked part is in no assembly; use Add for a single part.".into());
    };
    if sub.id == row.id || member_holding(list, row, pick).is_some() {
        return Err("The picked part is in this assembly already.".into());
    }
    let edits = vec![Edit::Attach {
        assembly: assembly_id(&row.id)?,
        part: assembly_id(&sub.id)?,
    }];
    Ok((
        edits,
        format!(
            "\"{}\" is a sub-assembly of \"{}\" now.",
            sub.name, row.name
        ),
    ))
}

/// The edits that make `part` the main part of `row`, attaching it first when it is not a member.
pub(crate) fn plan_set_main(row: &AssemblyRow, part: &str) -> Result<Vec<Edit>, String> {
    if row.main.as_deref() == Some(part) {
        return Err("This part is the main part already.".into());
    }
    let assembly = assembly_id(&row.id)?;
    let id = assembly_id(part)?;
    let mut steps = Vec::new();
    if !row.parts.iter().any(|p| p == part) {
        steps.push(Edit::Attach { assembly, part: id });
    }
    steps.push(Edit::SetMain { assembly, part: id });
    Ok(steps)
}

impl App {
    /// Starts a read of the verified assembly hierarchy.
    pub(crate) fn assembly_load(&mut self) {
        if self.source.read_only() || self.assembly.list_job.is_some() {
            return;
        }
        let store = self.source.store.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-assemblies-list".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let rows = beamcraft_commands::worker::assemblies_at(&worker, store, &control)?;
                    Ok(rows.into_iter().map(AssemblyRow::from).collect())
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.assembly.list_job = Some(rx);
        }
    }

    /// Polls the background `assemblies` listing and any running assembly command.
    pub(crate) fn poll_assembly(&mut self) {
        if let Some(rx) = &self.assembly.list_job {
            match rx.try_recv() {
                Ok(Ok(list)) => {
                    self.assembly.list_job = None;
                    if self.assembly.selected_assembly.is_none() {
                        self.assembly.selected_assembly = list.first().map(|a| a.id.clone());
                    } else if let Some(sel) = &self.assembly.selected_assembly
                        && !list.iter().any(|a| &a.id == sel)
                    {
                        self.assembly.selected_assembly = list.first().map(|a| a.id.clone());
                    }
                    self.assembly.list = list;
                    self.follow_shown_assembly();
                }
                Ok(Err(err)) => {
                    self.assembly.list_job = None;
                    self.assembly.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.assembly.list_job = None;
                }
            }
        }
        let Some(rx) = &self.assembly.commit_job else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(res) => res,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(ToolError::local(
                "OUTCOME_UNKNOWN",
                "The assembly edit ended without a result.",
            )),
        };
        self.assembly.commit_job = None;
        // A later edit in a sequence can be refused after earlier edits commit, so a refusal reads
        // the model again too.
        self.assembly_load();
        self.reload();
        let note = Some(result.map_err(|error| error.to_string()));
        if self.bench == super::workbench::Bench::Select {
            self.props_note = note;
        } else {
            self.assembly.note = note;
        }
    }

    /// Handles a click in the viewport while on `Bench::Assembly`.
    pub(crate) fn assembly_click(&mut self, ray: Ray) {
        if self.other_command_running() || self.assembly.busy() {
            return;
        }
        let Some(loaded) = &self.loaded else {
            return;
        };
        let picked = match self.views.active_view() {
            _ if let Some((id, _)) = self.offered_part(ray) => Ok(Some(id)),
            Some(view) => beamcraft_engine::views::pick_visible(
                &loaded.snapshot,
                view,
                ray.origin,
                ray.direction,
                self.selection.filter(),
                false,
            )
            .map(|hit| hit.map(|part| part.element_id.to_string()))
            .map_err(|e| ToolError::local("PICK_REFUSED", e.to_string())),
            None => pick_in(&loaded.snapshot, &ray, self.selection.filter()),
        };
        match picked {
            Ok(Some(id)) => {
                self.assembly.pick(id);
                self.assembly.note = Some(Ok(if self.assembly.parts.is_empty() {
                    "Main part picked. Click other parts to add them.".into()
                } else {
                    format!(
                        "Main part + {} other part(s) picked.",
                        self.assembly.parts.len()
                    )
                }));
            }
            Ok(None) => {
                self.assembly.note = Some(Err("No part was hit; click a model part.".into()));
            }
            Err(error) => self.assembly.note = Some(Err(error.to_string())),
        }
    }

    /// Runs one gesture: its edits go to the worker together and land as one revision.
    fn run_assembly_batch(&mut self, edits: Vec<Edit>, summary: String) {
        if self.other_command_running() || self.assembly.busy() {
            self.assembly.note = Some(Err("Another command is running; wait for it.".into()));
            return;
        }
        let store = self.source.store.clone();
        let actor = self.source.actor.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-assembly-edit".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    beamcraft_commands::worker::edit_assembly_at(
                        &worker,
                        EditAssembly {
                            store,
                            actor,
                            edits,
                        },
                        &control,
                    )?;
                    Ok(summary)
                })();
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.assembly.commit_job = Some(rx);
                self.assembly.note = None;
            }
            Err(_) => {
                self.assembly.note = Some(Err("The assembly command could not be started.".into()));
            }
        }
    }

    /// What the assembly tool waits for next, for the status bar.
    pub(crate) fn assembly_prompt(&self) -> &'static str {
        if self.assembly.main_part.is_none() {
            "Click the main part of the assembly."
        } else {
            "Click other parts to pick them, then Create assembly or a change below."
        }
    }

    /// Bottom action bar for `Bench::Assembly`.
    pub(crate) fn assembly_actions(&mut self, ui: &mut egui::Ui) {
        let busy = self.assembly.busy() || self.other_command_running();
        let done = crate::kit::actions(ui, "Create assembly", !busy, "Cancel", busy);
        if done.primary {
            self.start_create_assembly();
        }
        if done.cancel {
            self.assembly.clear_picks();
            self.set_bench(super::workbench::Bench::Select);
        }
    }

    fn start_create_assembly(&mut self) {
        let mut prepare = || -> Result<(Vec<Edit>, String), String> {
            let label = self.assembly.name.trim().to_owned();
            if label.is_empty() {
                return Err("Name: enter a label for the assembly.".into());
            }
            if label.len() > MAX_TEXT {
                return Err(format!("Name: at most {MAX_TEXT} bytes."));
            }
            let id = beamcraft_host::ids::IdSource::system()
                .next_id()
                .map_err(|_| "No assembly identity could be made.")?;
            let raw = id.to_string();
            let assembly = assembly_id(&raw)?;
            let steps = plan_create(
                assembly,
                &label,
                self.assembly.main_part.as_deref(),
                &self.assembly.parts,
            )?;
            self.assembly.selected_assembly = Some(raw);
            self.assembly.clear_picks();
            Ok((steps, format!("Assembly \"{label}\" created.")))
        };
        match prepare() {
            Ok((steps, summary)) => self.run_assembly_batch(steps, summary),
            Err(error) => self.assembly.note = Some(Err(error)),
        }
    }

    fn run_assembly_plan(&mut self, plan: Result<(Vec<Edit>, String), String>) {
        match plan {
            Ok((edits, summary)) => {
                self.assembly.clear_picks();
                self.run_assembly_batch(edits, summary);
            }
            Err(error) => self.assembly.note = Some(Err(error)),
        }
    }

    /// Renders the Assemblies inspector panel.
    pub(crate) fn assembly_panel(&mut self, ui: &mut egui::Ui) {
        use crate::kit;
        use crate::theme::{self, Icon, Palette};
        let palette = Palette::current(ui);
        ui.set_max_width(ui.available_width());
        kit::type_header(ui, Icon::Assembly, "Assemblies", |ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(
                    ui,
                    Icon::Refresh,
                    "Reload assemblies",
                    !self.assembly.busy() && self.assembly.list_job.is_none(),
                )
                .clicked()
                {
                    self.assembly_load();
                }
            });
        });

        let busy = self.assembly.busy() || self.other_command_running();
        let selection = self.selection_ids();
        let main_label = self
            .assembly
            .main_part
            .as_deref()
            .map(|id| self.part_label(id));

        kit::section(ui, "asm", "Picked parts", true, |ui| {
            super::field(ui, "Name", &mut self.assembly.name);
            kit::prop_info(ui, "Main part", main_label.as_deref(), "—");
            let count_text = (!self.assembly.parts.is_empty())
                .then(|| format!("{} part(s)", self.assembly.parts.len()));
            kit::prop_info(ui, "Other parts", count_text.as_deref(), "—");
            match kit::button_row(
                ui,
                [
                    (
                        "Use selection",
                        "Pick the selected parts; the first one is the main part.",
                        !busy && !selection.is_empty(),
                    ),
                    (
                        "Clear picks",
                        "Forget the picked parts.",
                        !busy && self.assembly.main_part.is_some(),
                    ),
                ],
            ) {
                Some(0) => self.assembly.pick_selection(&selection),
                Some(_) => self.assembly.clear_picks(),
                None => {}
            }
        });

        kit::section(ui, "asm", "Numbering series", true, |ui| {
            super::field(ui, "Assembly prefix", &mut self.numbering.assembly_prefix);
            super::field(ui, "Start number", &mut self.numbering.assembly_start);
        });

        kit::section(ui, "asm", "Edit assembly", true, |ui| {
            if self.assembly.list.is_empty() {
                kit::prop_row(ui, "Status", |ui| {
                    ui.label(
                        egui::RichText::new("No assemblies in model yet.")
                            .size(11.0)
                            .color(palette.muted),
                    );
                });
                return;
            }
            let current_id = self.assembly.selected_assembly.clone().unwrap_or_default();
            let current_label = self
                .assembly
                .list
                .iter()
                .find(|a| a.id == current_id)
                .map_or_else(
                    || "Select assembly…".to_owned(),
                    |a| format!("{} ({} parts)", a.name, a.parts.len()),
                );
            kit::prop_row(ui, "Assembly", |ui| {
                egui::ComboBox::from_id_salt("assembly-select")
                    .width((ui.available_width() - kit::FIT).max(80.0))
                    .truncate()
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        for row in &self.assembly.list {
                            let text = format!("{} ({} parts)", row.name, row.parts.len());
                            ui.selectable_value(
                                &mut self.assembly.selected_assembly,
                                Some(row.id.clone()),
                                text,
                            );
                        }
                    });
            });
            let Some(active) = self
                .assembly
                .list
                .iter()
                .find(|a| Some(&a.id) == self.assembly.selected_assembly.as_ref())
                .cloned()
            else {
                return;
            };
            self.assembly_members(ui, &active);

            let picked = self.assembly.picked();
            let main_pick = self.assembly.main_part.clone();
            let some = !busy && !picked.is_empty();
            let plan = match kit::button_row(
                ui,
                [
                    (
                        "Add picked",
                        "Attach the picked parts to this assembly.",
                        some,
                    ),
                    (
                        "Remove picked",
                        "Detach the picked parts from this assembly.",
                        some,
                    ),
                ],
            ) {
                Some(0) => Some(plan_add(&active, &picked).map(|edits| {
                    let summary = format!("{} part(s) added to \"{}\".", edits.len(), active.name);
                    (edits, summary)
                })),
                Some(_) => Some(plan_remove(&self.assembly.list, &active, &picked)),
                None => None,
            };
            let nested = match (
                kit::button_row(
                    ui,
                    [
                        (
                            "Add as sub-assembly",
                            "Nest the assembly of the first picked part in this assembly.",
                            some,
                        ),
                        (
                            "Set as main part",
                            "Make the first picked part the main part.",
                            some,
                        ),
                    ],
                ),
                main_pick.as_deref(),
            ) {
                (Some(0), Some(part)) => Some(plan_add_sub(&self.assembly.list, &active, part)),
                (Some(_), Some(part)) => Some(
                    plan_set_main(&active, part)
                        .map(|edits| (edits, format!("Main part of \"{}\" changed.", active.name))),
                ),
                _ => None,
            };
            let whole = match kit::button_row(
                ui,
                [
                    (
                        "Select all parts",
                        "Select the whole assembly in the view.",
                        !active.parts.is_empty(),
                    ),
                    (
                        "Explode assembly",
                        "Dissolve the assembly; its parts stay in the model.",
                        !busy,
                    ),
                ],
            ) {
                Some(0) => {
                    self.select_assembly_row(&active);
                    None
                }
                Some(_) => Some(assembly_id(&active.id).map(|id| {
                    (
                        vec![Edit::Explode { id }],
                        format!("Assembly \"{}\" exploded.", active.name),
                    )
                })),
                None => None,
            };
            if let Some(plan) = plan.or(nested).or(whole) {
                self.run_assembly_plan(plan);
            }
        });
    }

    /// The members of one assembly, main part first: each row selects its part or sub-assembly.
    fn assembly_members(&mut self, ui: &mut egui::Ui, active: &AssemblyRow) {
        use crate::kit;
        /// Rows listed before the rest are summed up, so a large assembly keeps the panel short.
        const SHOWN: usize = 40;
        let members = members_in_order(active);
        let mut chosen = None;
        for (index, part) in members.iter().take(SHOWN).enumerate() {
            let role = if active.main.as_ref() == Some(*part) {
                "Main part"
            } else if index == 0 || (index == 1 && active.main.is_some()) {
                "Other parts"
            } else {
                ""
            };
            let nested = self.assembly.list.iter().find(|a| &a.id == *part);
            let label = nested.map_or_else(|| self.part_label(part), |a| a.name.clone());
            if kit::prop_button(ui, role, &label) {
                chosen = Some((*part).clone());
            }
        }
        if members.len() > SHOWN {
            let more = format!("and {} more", members.len().saturating_sub(SHOWN));
            kit::prop_info(ui, "", Some(&more), "");
        }
        if active.main.is_none() {
            kit::prop_info(ui, "Main part", None, "Not set");
        }
        let Some(member) = chosen else {
            return;
        };
        if let Some(nested) = self.assembly.list.iter().find(|a| a.id == member).cloned() {
            self.select_assembly_row(&nested);
        } else {
            self.drop_grid_edit();
            self.clear_multi_selection();
            self.editor.select_id(member);
            self.refresh_selection();
        }
    }

    /// The assembly whose own properties the panel shows: the one selected as a whole, while the
    /// selection still is its parts.
    pub(crate) fn shown_assembly(&self) -> Option<&AssemblyRow> {
        let id = self.assembly.shown.as_ref()?;
        let row = self.assembly.list.iter().find(|a| &a.id == id)?;
        let parts: BTreeSet<_> = leaf_parts(&self.assembly.list, row).into_iter().collect();
        let selected: BTreeSet<_> = self.selection_ids().into_iter().collect();
        (parts == selected).then_some(row)
    }

    /// Keeps the selection on the parts of the shown assembly after its membership changed.
    fn follow_shown_assembly(&mut self) {
        let Some(id) = self.assembly.shown.clone() else {
            return;
        };
        let row = self.assembly.list.iter().find(|a| a.id == id).cloned();
        let primary = self.editor.selected().map(|s| s.id.clone());
        match (row, primary) {
            (Some(row), Some(primary))
                if leaf_parts(&self.assembly.list, &row).contains(&primary) =>
            {
                self.apply_assembly_highlight(&row);
            }
            // The assembly is gone, or the selected part left it: the part stays selected alone.
            _ => self.clear_multi_selection(),
        }
    }

    /// The properties of an assembly selected as a whole: its own name, series, members and
    /// quantities, not those its parts have in common.
    pub(crate) fn assembly_properties(&mut self, ui: &mut egui::Ui, row: &AssemblyRow) {
        use crate::kit;
        kit::type_box(ui, crate::theme::Icon::Assembly, "Assembly");
        let busy = self.assembly.busy() || self.other_command_running();
        let edit = match self.assembly.name_edit.take() {
            Some(edit) if edit.id == row.id && edit.stored == row.name => edit,
            // A name typed and not applied yet stays when the model changes under it.
            Some(edit) if edit.id == row.id && edit.text != edit.stored => NameEdit {
                stored: row.name.clone(),
                ..edit
            },
            _ => NameEdit {
                id: row.id.clone(),
                stored: row.name.clone(),
                text: row.name.clone(),
            },
        };
        let edit = self.assembly.name_edit.insert(edit);
        ui.add_enabled_ui(!busy, |ui| {
            kit::section(ui, "assembly", "Identity", true, |ui| {
                kit::mark_next_changed(ui, edit.text != edit.stored);
                super::field(ui, "Name", &mut edit.text);
            });
            kit::section(ui, "assembly", "Numbering series", true, |ui| {
                super::field(ui, "Assembly prefix", &mut self.numbering.assembly_prefix);
                super::field(ui, "Start number", &mut self.numbering.assembly_start);
            });
        });
        let parent = row
            .parent
            .as_ref()
            .and_then(|id| self.assembly.list.iter().find(|a| &a.id == id))
            .cloned();
        kit::section(ui, "assembly", "Parts", true, |ui| {
            self.assembly_members(ui, row);
            if let Some(parent) = &parent
                && kit::prop_button(ui, "Part of", &parent.name)
            {
                self.select_assembly_row(parent);
            }
            if kit::prop_button(ui, "Edit", "Open Assemblies") {
                self.assembly.selected_assembly = Some(row.id.clone());
                self.set_bench(super::workbench::Bench::Assembly);
            }
        });
        let count = leaf_parts(&self.assembly.list, row).len();
        let mass = self.point_selection_details().and_then(total_mass);
        kit::section(ui, "assembly", "Quantities", true, |ui| {
            kit::prop_value(ui, "Number of parts", &count.to_string(), None);
            match mass {
                Some(mass) => kit::prop_value(ui, "Mass", &super::display_round(mass), Some("kg")),
                None => kit::prop_value(ui, "Mass", "Not available", None),
            }
        });
    }

    /// Apply and Reset of the assembly properties.
    pub(crate) fn assembly_property_actions(&mut self, ui: &mut egui::Ui, row: &AssemblyRow) {
        let busy = self.assembly.busy() || self.other_command_running();
        let changed = self
            .assembly
            .name_edit
            .as_ref()
            .filter(|edit| edit.id == row.id && edit.text != edit.stored)
            .map(|edit| edit.text.trim().to_owned());
        let enabled = changed.is_some() && !busy;
        let (apply, reset) = super::apply_reset(ui, enabled, enabled);
        if apply && let Some(name) = changed {
            let plan = if name.is_empty() {
                Err("Name: enter a label for the assembly.".to_owned())
            } else {
                assembly_id(&row.id).map(|id| {
                    let summary = format!("Assembly renamed to \"{name}\".");
                    (vec![Edit::Rename { id, name }], summary)
                })
            };
            match plan {
                Ok((edits, summary)) => self.run_assembly_batch(edits, summary),
                Err(error) => self.props_note = Some(Err(error)),
            }
        }
        if reset {
            self.assembly.name_edit = None;
        }
    }
}

/// The mass of all `parts` in kilograms, or `None` while one of them has no current mass.
fn total_mass(parts: &[crate::props::Details]) -> Option<f64> {
    parts
        .iter()
        .map(|part| {
            part.quantities
                .mass_kg
                .filter(|_| part.quantities.mass_status.as_deref() == Some("current"))
        })
        .sum()
}

/// The members of `row` in panel order: the main part first, then the others.
pub(crate) fn members_in_order(row: &AssemblyRow) -> Vec<&String> {
    let mut members: Vec<&String> = row.main.iter().collect();
    members.extend(row.parts.iter().filter(|p| row.main.as_ref() != Some(*p)));
    members
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        App, AssemblyRow, Panel, leaf_parts, member_holding, members_in_order, plan_add,
        plan_add_sub, plan_create, plan_remove, plan_set_main,
    };
    use beamcraft_commands::assembly::Edit;
    use beamcraft_model::id::ElementId;

    const ASSEMBLY: &str = "019a7bf0-0000-7000-8000-0000000000a1";
    const A: &str = "019a7bf0-0000-7000-8000-000000000001";
    const B: &str = "019a7bf0-0000-7000-8000-000000000002";
    const C: &str = "019a7bf0-0000-7000-8000-000000000003";

    fn id(text: &str) -> ElementId {
        ElementId::parse(text).unwrap()
    }

    fn row(main: Option<&str>, parts: &[&str]) -> AssemblyRow {
        AssemblyRow {
            id: ASSEMBLY.into(),
            name: "Frame".into(),
            parent: None,
            main: main.map(str::to_owned),
            parts: parts.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    #[test]
    fn the_first_pick_is_main_and_later_picks_toggle() {
        let mut panel = Panel::empty();
        panel.pick(A.into());
        panel.pick(B.into());
        panel.pick(C.into());
        panel.pick(B.into());
        panel.pick(A.into());
        assert_eq!(panel.picked(), [A, C]);
        panel.pick_selection(&[C.into(), A.into(), C.into()]);
        assert_eq!(panel.main_part.as_deref(), Some(C));
        assert_eq!(panel.picked(), [C, A]);
        panel.clear_picks();
        assert!(panel.picked().is_empty());
    }

    #[test]
    fn a_new_assembly_names_its_main_part_before_the_others() {
        let steps = plan_create(id(ASSEMBLY), "Frame", Some(A), &[B.into()]).unwrap();
        assert_eq!(
            steps,
            [
                Edit::Create {
                    id: id(ASSEMBLY),
                    name: "Frame".into()
                },
                Edit::Attach {
                    assembly: id(ASSEMBLY),
                    part: id(A)
                },
                Edit::SetMain {
                    assembly: id(ASSEMBLY),
                    part: id(A)
                },
                Edit::Attach {
                    assembly: id(ASSEMBLY),
                    part: id(B)
                },
            ]
        );
        assert_eq!(
            plan_create(id(ASSEMBLY), "Empty", None, &[]).unwrap().len(),
            1
        );
        assert!(plan_create(id(ASSEMBLY), "Bad", Some("not an id"), &[]).is_err());
    }

    #[test]
    fn adding_skips_members_and_says_when_nothing_is_new() {
        let current = row(Some(A), &[A, B]);
        assert_eq!(
            plan_add(&current, &[A.into(), C.into()]).unwrap(),
            [Edit::Attach {
                assembly: id(ASSEMBLY),
                part: id(C)
            }]
        );
        assert!(plan_add(&current, &[B.into(), ASSEMBLY.into()]).is_err());
    }

    #[test]
    fn removing_the_main_part_names_another_one_first() {
        let current = row(Some(A), &[A, B, C]);
        let (steps, note) = plan_remove(&[], &current, &[A.into()]).unwrap();
        assert_eq!(
            steps,
            [
                Edit::SetMain {
                    assembly: id(ASSEMBLY),
                    part: id(B)
                },
                Edit::Detach { part: id(A) },
            ]
        );
        assert!(note.contains("main"));
        let (steps, _) = plan_remove(&[], &current, &[C.into(), "x".into()]).unwrap();
        assert_eq!(steps, [Edit::Detach { part: id(C) }]);
        assert!(plan_remove(&[], &row(Some(A), &[A, B]), &[C.into()]).is_err());
    }

    #[test]
    fn removing_every_member_explodes_the_assembly() {
        let (steps, note) =
            plan_remove(&[], &row(Some(A), &[A, B]), &[B.into(), A.into()]).unwrap();
        assert_eq!(steps, [Edit::Explode { id: id(ASSEMBLY) }]);
        assert!(note.contains("exploded"));
    }

    #[test]
    fn a_new_main_part_is_attached_first_when_it_is_not_a_member() {
        let current = row(Some(A), &[A, B]);
        assert_eq!(
            plan_set_main(&current, B).unwrap(),
            [Edit::SetMain {
                assembly: id(ASSEMBLY),
                part: id(B)
            }]
        );
        assert_eq!(
            plan_set_main(&current, C).unwrap(),
            [
                Edit::Attach {
                    assembly: id(ASSEMBLY),
                    part: id(C)
                },
                Edit::SetMain {
                    assembly: id(ASSEMBLY),
                    part: id(C)
                },
            ]
        );
        assert!(plan_set_main(&current, A).is_err());
    }

    #[test]
    fn members_are_listed_with_the_main_part_first() {
        assert_eq!(members_in_order(&row(Some(B), &[A, B, C])), [B, A, C]);
        assert_eq!(members_in_order(&row(None, &[A, B])), [A, B]);
    }

    #[test]
    fn a_pick_inside_a_sub_assembly_takes_the_sub_assembly_out_whole() {
        const SUB: &str = "019a7bf0-0000-7000-8000-0000000000a2";
        let outer = row(Some(A), &[A, SUB]);
        let mut sub = row(Some(B), &[B, C]);
        sub.id = SUB.into();
        sub.parent = Some(ASSEMBLY.into());
        let list = [outer.clone(), sub];
        assert_eq!(member_holding(&list, &outer, C).as_deref(), Some(SUB));
        assert_eq!(member_holding(&list, &outer, A).as_deref(), Some(A));
        let (steps, _) = plan_remove(&list, &outer, &[B.into(), C.into()]).unwrap();
        assert_eq!(steps, [Edit::Detach { part: id(SUB) }]);
        assert_eq!(leaf_parts(&list, &outer), [A, B, C]);
    }

    #[test]
    fn adding_as_a_sub_assembly_nests_the_topmost_assembly_of_the_pick() {
        const SUB: &str = "019a7bf0-0000-7000-8000-0000000000a2";
        const TOP: &str = "019a7bf0-0000-7000-8000-0000000000a3";
        let target = row(Some(A), &[A]);
        let mut sub = row(Some(B), &[B]);
        sub.id = SUB.into();
        sub.parent = Some(TOP.into());
        let mut top = row(Some(C), &[C, SUB]);
        top.id = TOP.into();
        let list = [target.clone(), sub, top];
        let (steps, note) = plan_add_sub(&list, &target, B).unwrap();
        assert_eq!(
            steps,
            [Edit::Attach {
                assembly: id(ASSEMBLY),
                part: id(TOP)
            }]
        );
        assert!(note.contains("sub-assembly"));
        assert!(plan_add_sub(&list, &target, A).is_err(), "already in it");
        assert!(
            plan_add_sub(&list, &target, "019a7bf0-0000-7000-8000-0000000000ff").is_err(),
            "a loose part has no assembly to nest"
        );
    }

    /// A workshop weld makes an assembly; selected as a whole it shows its own properties, and a
    /// model that moves meanwhile is read again without a warning.
    #[test]
    fn a_selected_assembly_shows_its_own_properties_and_follows_the_model() {
        use crate::props::State;
        use std::time::{Duration, Instant};
        let mut app = crate::app::tests::headless().expect("a graphics adapter is required");
        let store = app.source.config_dir.as_ref().unwrap().join("assembly");
        std::fs::create_dir(&store).unwrap();
        app.source.store = store.clone();
        let cli = crate::app::tests::workspace_cli();
        let run = |args: &[&str]| {
            let output = std::process::Command::new(&cli)
                .args(args)
                .arg("--store")
                .arg(&store)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(output.status.success(), "{text}");
            crate::tools::decode(&output.stdout).unwrap()
        };
        let plate = |name: &str| {
            let created = run(&[
                "create-plate",
                "--name",
                name,
                "--width",
                "300",
                "--length",
                "250",
                "--thickness",
                "10",
            ]);
            crate::tools::text(created.get("plate").unwrap(), "element_id").unwrap()
        };
        let (main, second) = (plate("Gusset"), plate("Flange"));
        const WELD: &str = "019a7bf0-0000-7000-8000-0000000000c1";
        run(&[
            "create-weld",
            "--name",
            "W",
            "--new-id",
            WELD,
            "--main",
            &main,
            "--secondary",
            &second,
            "--size",
            "6",
            "--location",
            "workshop",
            "--side",
            "both",
        ]);
        fn wait(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(app) {
                assert!(Instant::now() < deadline, "timed out: {what}");
                app.poll_assembly();
                app.poll_select();
                app.poll_reload();
                app.refresh_stale_properties();
                app.poll_part_properties();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let labels = |app: &mut App| {
            let output = egui::Context::default().run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(420.0, 1200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    app.props_panel(ui);
                    app.property_actions(ui);
                },
            );
            let texts: Vec<String> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            output.drop_without_applying_deltas();
            texts
        };
        app.set_bench(super::super::workbench::Bench::Select);
        app.reload();
        wait(&mut app, "the assembly list", |app| {
            !app.assembly.list.is_empty() && app.loaded.is_some()
        });
        let row = app.assembly.list.first().unwrap().clone();
        assert_eq!(row.main.as_deref(), Some(main.as_str()));
        app.select_assembly_row(&row);
        wait(&mut app, "the part readings", |app| {
            app.point_selection_details().is_some()
        });
        let shown = labels(&mut app);
        for expected in [
            "Assembly",
            "Gusset",
            "Main part",
            "Other parts",
            "Number of parts",
            "2",
            "Apply",
        ] {
            assert!(shown.iter().any(|t| t == expected), "{expected}: {shown:?}");
        }
        assert!(!shown.iter().any(|t| t.contains("selected") || t == "Mixed"));

        // A rename through the worker keeps the assembly selected under its new name.
        let id = id(&row.id);
        app.run_assembly_batch(
            vec![Edit::Rename {
                id,
                name: "Portal".into(),
            }],
            "Assembly renamed.".into(),
        );
        wait(&mut app, "the new name", |app| {
            app.assembly
                .list
                .first()
                .is_some_and(|a| a.name == "Portal")
        });
        assert!(labels(&mut app).iter().any(|t| t == "Portal"));
        assert!(matches!(app.props_note, Some(Ok(_))));

        // A member chosen in the list is selected alone, with its own properties.
        app.clear_multi_selection();
        app.editor.select_id(main.clone());
        app.refresh_selection();
        wait(&mut app, "the main part", |app| {
            app.select_job.is_none() && app.reload_job.is_none()
        });
        wait(&mut app, "a current reading", |app| {
            matches!(app.props.state(), Some(State::Current)) && app.props.head_known()
        });
        assert!(app.shown_assembly().is_none());

        // Another process deletes the weld: the parts are loose, what was typed stays, and no
        // warning is shown.
        app.props.form.class = "7".into();
        run(&["delete-element", "--id", WELD]);
        app.reload();
        wait(&mut app, "the loose parts", |app| {
            app.assembly.list.is_empty() && app.reload_job.is_none()
        });
        let warned = |texts: &[String]| {
            texts
                .iter()
                .any(|t| t.contains("The model changed") || t == "Reload properties")
        };
        assert!(!warned(&labels(&mut app)));
        wait(&mut app, "the new reading", |app| {
            app.select_job.is_none() && matches!(app.props.state(), Some(State::Current))
        });
        assert!(!warned(&labels(&mut app)));
        assert_eq!(app.props.form.class, "7");
    }
}
