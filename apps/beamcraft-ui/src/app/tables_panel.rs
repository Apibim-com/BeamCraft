// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Native Schedules & BOM workspace (#847): Project Browser `Schedules` tab, full-screen
//! central spreadsheet view, right-side Schedule Inspector, custom I05 schedule builder,
//! CSV/HTML export and one-click placement of live tables onto an open drawing sheet.

use super::App;
use super::drawing_workspace::WorkspaceMode;
use crate::command;
use crate::kit;
use crate::theme::{self, Icon, Kind, Palette};
use crate::tools::ToolError;
use beamcraft_commands::drawing::extras::{DrawingTable, DrawingTableScope, DrawingTableSource};
use beamcraft_commands::worker::{
    self, ScheduleCatalog, ScheduleEdit, TableData, TableExport, TableExportFormat, TablePreset,
    TableQuery,
};
use beamcraft_host::control::Cancellation;
use egui::{RichText, Ui, vec2};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// Standard I05 columns offered in the custom schedule builder.
const STANDARD_COLUMNS: &[(&str, &str, bool)] = &[
    ("mark", "Mark", false),
    ("kind", "Kind", false),
    ("name", "Name", false),
    ("profile", "Profile", false),
    ("material", "Material", false),
    ("length_mm", "Length (mm)", true),
    ("area_mm2", "Area (mm2)", true),
    ("volume_m3", "Volume (m3)", true),
    ("mass_kg", "Mass (kg)", true),
];

/// Builder state for defining a new I05 schedule template.
pub(crate) struct ScheduleBuilder {
    pub(crate) open: bool,
    pub(crate) name: String,
    pub(crate) columns: Vec<(String, bool, bool)>,
    pub(crate) group_by: String,
    pub(crate) sort_by: String,
}

impl ScheduleBuilder {
    fn new() -> Self {
        Self {
            open: false,
            name: "Steel schedule".into(),
            columns: STANDARD_COLUMNS
                .iter()
                .map(|(token, _, numeric)| {
                    let selected = matches!(
                        *token,
                        "mark" | "name" | "profile" | "material" | "length_mm" | "mass_kg"
                    );
                    let total = *numeric && *token == "mass_kg";
                    ((*token).to_owned(), selected, total)
                })
                .collect(),
            group_by: "profile".into(),
            sort_by: "mark".into(),
        }
    }

    fn build_json(&self) -> Result<String, String> {
        use beamcraft_json::{Json, Limits};
        let mut cols = Vec::new();
        let mut selected_names = Vec::new();
        for (token, selected, total) in &self.columns {
            if !*selected {
                continue;
            }
            let is_std = STANDARD_COLUMNS.iter().any(|(t, _, _)| t == token);
            let is_numeric = STANDARD_COLUMNS
                .iter()
                .find(|(t, _, _)| t == token)
                .is_some_and(|(_, _, num)| *num);
            let key = if is_std { "column" } else { "attribute" };
            let mut fields = vec![(key, Json::text(token.as_str()))];
            if *total && is_numeric {
                fields.push(("total", Json::Bool(true)));
            }
            cols.push(Json::Object(
                fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            ));
            selected_names.push(token.clone());
        }
        if cols.is_empty() {
            return Err("Select at least one column for the schedule.".into());
        }
        let mut root = vec![
            ("version", Json::Number("1".to_owned())),
            ("columns", Json::Array(cols)),
        ];
        if !self.group_by.is_empty() && selected_names.iter().any(|c| c == &self.group_by) {
            root.push((
                "group_by",
                Json::Array(vec![Json::text(self.group_by.as_str())]),
            ));
        }
        if !self.sort_by.is_empty() && selected_names.iter().any(|c| c == &self.sort_by) {
            root.push((
                "sort_by",
                Json::Array(vec![Json::text(self.sort_by.as_str())]),
            ));
        }
        Json::Object(root.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
            .encode(&Limits::DEFAULT)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|_| "Could not encode schedule JSON.".to_owned())
    }
}

/// Reply of an asynchronous table export job.
type ExportReply = Result<(TableExportFormat, PathBuf, usize), ToolError>;

/// State of the native Schedules & BOM workspace.
pub(crate) struct TablesManager {
    pub(crate) has_open_tab: bool,
    pub(crate) browser_search: String,
    pub(crate) catalog_loaded: bool,
    pub(crate) active: TablePreset,
    pub(crate) show_groups: bool,
    pub(crate) catalog: ScheduleCatalog,
    pub(crate) data: Option<TableData>,
    pub(crate) builder: ScheduleBuilder,
    pub(crate) export_dir: String,
    pub(crate) note: Option<Result<String, String>>,
    query_job: Option<Receiver<Result<TableData, ToolError>>>,
    catalog_job: Option<Receiver<Result<ScheduleCatalog, ToolError>>>,
    edit_job: Option<Receiver<Result<String, ToolError>>>,
    export_job: Option<Receiver<ExportReply>>,
}

impl TablesManager {
    pub(crate) fn new() -> Self {
        Self {
            has_open_tab: false,
            browser_search: String::new(),
            catalog_loaded: false,
            active: TablePreset::PartList,
            show_groups: false,
            catalog: ScheduleCatalog {
                schedules: Vec::new(),
                attributes: Vec::new(),
            },
            data: None,
            builder: ScheduleBuilder::new(),
            export_dir: String::new(),
            note: None,
            query_job: None,
            catalog_job: None,
            edit_job: None,
            export_job: None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.query_job.is_some()
            || self.catalog_job.is_some()
            || self.edit_job.is_some()
            || self.export_job.is_some()
    }
}

fn preset_to_source(preset: &TablePreset) -> DrawingTableSource {
    match preset {
        TablePreset::PartList => DrawingTableSource::PartList,
        TablePreset::MaterialSummary => DrawingTableSource::MaterialSummary,
        TablePreset::AssemblyList => DrawingTableSource::AssemblyList,
        TablePreset::Schedule { name } => DrawingTableSource::Schedule { name: name.clone() },
    }
}

fn preset_slug(preset: &TablePreset) -> String {
    match preset {
        TablePreset::PartList => "part-list".to_owned(),
        TablePreset::MaterialSummary => "material-summary".to_owned(),
        TablePreset::AssemblyList => "assembly-list".to_owned(),
        TablePreset::Schedule { name } => name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect(),
    }
}

fn build_drawing_table(preset: &TablePreset, data: TableData) -> DrawingTable {
    let text_h = 2.4;
    let col_widths_mm = DrawingTable::default_widths(&data.headers, &data.rows, text_h);
    DrawingTable {
        id: format!("tbl-{}", data.revision_id.get(..8).unwrap_or("1")),
        title: data.title,
        source: preset_to_source(preset),
        scope: DrawingTableScope::WholeModel,
        origin_mm: [14.0, 280.0],
        headers: data.headers,
        col_widths_mm,
        rows: data.rows,
        totals: data.totals,
        row_height_mm: 5.5,
        header_height_mm: 6.5,
        text_height_mm: text_h,
        show_title: true,
    }
}

impl App {
    fn ensure_tables_export_dir(&mut self) {
        if self.tables.export_dir.is_empty() {
            self.tables.export_dir = self
                .source
                .store
                .join("exports")
                .to_string_lossy()
                .into_owned();
        }
    }

    /// Opens the full-screen Schedules workspace and switches Project Browser to `Schedules`.
    pub(crate) fn open_tables_manager(&mut self) {
        self.views.tab = crate::views::BrowserTab::Schedules;
        self.tables.has_open_tab = true;
        self.tables.builder.open = false;
        self.drawing_workspace.mode = WorkspaceMode::Schedule;
        self.ensure_tables_export_dir();
        self.tables_load_catalog();
        self.tables_query_active();
    }

    /// Opens a specific table preset or custom schedule in the full-screen Schedule workspace.
    pub(crate) fn open_schedule_preset(&mut self, preset: TablePreset) {
        self.tables.active = preset;
        self.tables.builder.open = false;
        self.tables.show_groups = false;
        self.tables.has_open_tab = true;
        self.drawing_workspace.mode = WorkspaceMode::Schedule;
        self.ensure_tables_export_dir();
        self.tables_query_active();
    }

    pub(crate) fn tables_load_catalog(&mut self) {
        if self.source.read_only() || self.tables.catalog_job.is_some() {
            return;
        }
        let store = self.source.store.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-tables-catalog".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    Ok(worker::list_schedules_at(&worker, store, &control)?)
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.tables.catalog_job = Some(rx);
        }
    }

    pub(crate) fn tables_query_active(&mut self) {
        if self.source.read_only() || self.tables.query_job.is_some() {
            return;
        }
        let query = TableQuery {
            store: self.source.store.clone(),
            preset: self.tables.active.clone(),
            scope_ids: None,
        };
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-tables-query".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    Ok(worker::query_table_at(&worker, query, &control)?)
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.tables.query_job = Some(rx);
            self.tables.note = None;
        }
    }

    fn tables_save_schedule(&mut self, name: String, template: Option<String>) {
        if self.source.read_only() || self.tables.edit_job.is_some() || self.other_command_running()
        {
            return;
        }
        let edit = ScheduleEdit {
            store: self.source.store.clone(),
            actor: self.source.actor.clone(),
            name: name.clone(),
            template,
        };
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-tables-edit".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let _rev = worker::edit_schedule_at(&worker, edit, &control)?;
                    Ok(name)
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.tables.edit_job = Some(rx);
            self.tables.note = None;
        }
    }

    fn tables_export(&mut self, format: TableExportFormat) {
        if self.source.read_only() || self.tables.export_job.is_some() {
            return;
        }
        self.ensure_tables_export_dir();
        let base_dir = if self.tables.export_dir.trim().is_empty() {
            self.source.store.join("exports")
        } else {
            PathBuf::from(self.tables.export_dir.trim())
        };
        let _ = std::fs::create_dir_all(&base_dir);
        let slug = preset_slug(&self.tables.active);
        let destination = base_dir.join(format!("{slug}.{}", format.as_str()));
        let dest_for_msg = destination.clone();
        let request = TableExport {
            query: TableQuery {
                store: self.source.store.clone(),
                preset: self.tables.active.clone(),
                scope_ids: None,
            },
            format,
            destination,
        };
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-tables-export".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let bytes = worker::export_table_at(&worker, request, &control)?;
                    Ok((format, dest_for_msg, bytes))
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.tables.export_job = Some(rx);
            self.tables.note = None;
        }
    }

    fn insert_active_table_into_drawing(&mut self) {
        let Some(data) = self.tables.data.clone() else {
            self.tables.note = Some(Err("Wait for the table to load first.".into()));
            return;
        };
        if !self.drawing_workspace.has_canvas() {
            self.tables.note = Some(Err(
                "Open a drawing from Project Browser → Drawings first.".into()
            ));
            return;
        }
        let table = build_drawing_table(&self.tables.active, data);
        self.drawing_workspace.insert_table(table);
        self.tables.note = Some(Ok("Table inserted into the open drawing.".into()));
    }

    pub(crate) fn poll_tables(&mut self) {
        if let Some(rx) = &self.tables.catalog_job {
            match rx.try_recv() {
                Ok(Ok(catalog)) => {
                    self.tables.catalog_job = None;
                    for attr in &catalog.attributes {
                        if !self
                            .tables
                            .builder
                            .columns
                            .iter()
                            .any(|(token, _, _)| token == attr)
                        {
                            self.tables
                                .builder
                                .columns
                                .push((attr.clone(), false, false));
                        }
                    }
                    self.tables.catalog = catalog;
                }
                Ok(Err(err)) => {
                    self.tables.catalog_job = None;
                    self.tables.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.tables.catalog_job = None,
            }
        }
        if let Some(rx) = &self.tables.query_job {
            match rx.try_recv() {
                Ok(Ok(data)) => {
                    self.tables.query_job = None;
                    self.tables.data = Some(data);
                }
                Ok(Err(err)) => {
                    self.tables.query_job = None;
                    self.tables.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.tables.query_job = None,
            }
        }
        if let Some(rx) = &self.tables.edit_job {
            match rx.try_recv() {
                Ok(Ok(name)) => {
                    self.tables.edit_job = None;
                    self.tables.builder.open = false;
                    self.tables.note = Some(Ok(format!("Schedule \"{name}\" updated.")));
                    self.tables_load_catalog();
                    self.tables_query_active();
                    self.reload();
                }
                Ok(Err(err)) => {
                    self.tables.edit_job = None;
                    self.tables.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.tables.edit_job = None,
            }
        }
        if let Some(rx) = &self.tables.export_job {
            match rx.try_recv() {
                Ok(Ok((format, path, bytes))) => {
                    self.tables.export_job = None;
                    self.tables.note = Some(Ok(format!(
                        "Exported {} ({bytes} bytes) → {}",
                        format.as_str().to_uppercase(),
                        path.display()
                    )));
                }
                Ok(Err(err)) => {
                    self.tables.export_job = None;
                    self.tables.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.tables.export_job = None,
            }
        }
    }

    /// Left Project Browser `Schedules` tab: Standard BOM tables + saved custom I05 schedules.
    pub(crate) fn schedules_browser_tab(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        if !self.tables.catalog_loaded && self.tables.catalog_job.is_none() {
            self.tables.catalog_loaded = true;
            self.tables_load_catalog();
        }
        let busy = self.tables.busy();
        let store_free = !self.source.read_only();
        let has_drawing = self.drawing_workspace.has_canvas();

        let mut open_preset: Option<TablePreset> = None;
        let mut new_schedule = false;
        let mut delete_schedule: Option<String> = None;
        let mut refresh = false;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            kit::search_field(
                ui,
                &mut self.tables.browser_search,
                "Search schedules",
                52.0,
            );
            if theme::icon_button(ui, Icon::Plus, "New custom schedule", store_free && !busy)
                .clicked()
            {
                new_schedule = true;
            }
            if theme::icon_button(ui, Icon::Refresh, "Refresh schedules", !busy).clicked() {
                refresh = true;
            }
        });
        ui.add_space(6.0);

        let query = self.tables.browser_search.trim().to_lowercase();
        let in_schedule = self.drawing_workspace.in_schedule();

        egui::ScrollArea::vertical()
            .id_salt("schedules-browser-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::CollapsingHeader::new(
                    RichText::new("Standard (3)")
                        .size(11.5)
                        .strong()
                        .color(palette.text),
                )
                .id_salt("schedules-folder-standard")
                .default_open(true)
                .show(ui, |ui| {
                    for (preset, label) in [
                        (TablePreset::PartList, "Part list"),
                        (TablePreset::MaterialSummary, "Material summary (BOM)"),
                        (TablePreset::AssemblyList, "Assembly list"),
                    ] {
                        if !query.is_empty() && !label.to_lowercase().contains(&query) {
                            continue;
                        }
                        let active = in_schedule
                            && !self.tables.builder.open
                            && self.tables.active == preset;
                        let resp = ui.selectable_label(active, label);
                        if resp.clicked() {
                            open_preset = Some(preset.clone());
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Open schedule").clicked() {
                                open_preset = Some(preset.clone());
                                ui.close();
                            }
                            if ui
                                .add_enabled(
                                    has_drawing,
                                    egui::Button::new("Open & insert into drawing"),
                                )
                                .clicked()
                            {
                                open_preset = Some(preset.clone());
                                ui.close();
                            }
                        });
                    }
                });

                let custom_list = self.tables.catalog.schedules.clone();
                let custom_count = custom_list
                    .iter()
                    .filter(|s| query.is_empty() || s.name.to_lowercase().contains(&query))
                    .count();
                egui::CollapsingHeader::new(
                    RichText::new(format!("Custom ({custom_count})"))
                        .size(11.5)
                        .strong()
                        .color(palette.text),
                )
                .id_salt("schedules-folder-custom")
                .default_open(true)
                .show(ui, |ui| {
                    if custom_count == 0 {
                        ui.label(
                            RichText::new("No custom schedules yet.")
                                .size(11.0)
                                .color(palette.muted),
                        );
                    } else {
                        for item in custom_list {
                            if !query.is_empty() && !item.name.to_lowercase().contains(&query) {
                                continue;
                            }
                            let preset = TablePreset::Schedule {
                                name: item.name.clone(),
                            };
                            let active = in_schedule
                                && !self.tables.builder.open
                                && self.tables.active == preset;
                            let resp = ui.selectable_label(active, &item.name);
                            if resp.clicked() {
                                open_preset = Some(preset.clone());
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Open schedule").clicked() {
                                    open_preset = Some(preset.clone());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(store_free && !busy, egui::Button::new("Delete"))
                                    .clicked()
                                {
                                    delete_schedule = Some(item.name.clone());
                                    ui.close();
                                }
                            });
                        }
                    }
                });
            });

        if new_schedule {
            self.tables.has_open_tab = true;
            self.tables.builder.open = true;
            self.drawing_workspace.mode = WorkspaceMode::Schedule;
            self.ensure_tables_export_dir();
        }
        if refresh {
            self.tables_load_catalog();
            if self.tables.has_open_tab {
                self.tables_query_active();
            }
        }
        if let Some(preset) = open_preset {
            self.open_schedule_preset(preset);
        }
        if let Some(name) = delete_schedule {
            self.tables_save_schedule(name, None);
        }
    }

    /// Full-screen Schedule / BOM central workspace panel (replaces 3D viewport when in Schedule Mode).
    pub(crate) fn schedule_central_panel(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        let busy = self.tables.busy();
        let has_drawing = self.drawing_workspace.has_canvas();

        let mut refresh = false;
        let mut save_schedule: Option<(String, Option<String>)> = None;
        let mut export_fmt: Option<TableExportFormat> = None;
        let mut insert_into_drawing = false;
        let mut back_to_3d = false;

        egui::Frame::new()
            .fill(palette.page)
            .inner_margin(egui::Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.tables.builder.open {
                    ui.horizontal(|ui| {
                        ui.label(theme::bold("New custom schedule", 16.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::button(ui, Kind::Secondary, "← 3D Model", true).clicked() {
                                back_to_3d = true;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Template name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.tables.builder.name)
                                .desired_width(260.0),
                        );
                    });
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("Columns & totals")
                            .size(12.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .max_height(320.0)
                        .show(ui, |ui| {
                            egui::Grid::new("schedule-builder-cols")
                                .num_columns(3)
                                .striped(true)
                                .spacing([20.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("Include").size(11.0).color(palette.muted),
                                    );
                                    ui.label(
                                        RichText::new("Column").size(11.0).color(palette.muted),
                                    );
                                    ui.label(
                                        RichText::new("Total").size(11.0).color(palette.muted),
                                    );
                                    ui.end_row();
                                    for (token, selected, total) in &mut self.tables.builder.columns
                                    {
                                        let (label, numeric) = STANDARD_COLUMNS
                                            .iter()
                                            .find(|(t, _, _)| t == token)
                                            .map_or((token.as_str(), false), |(_, l, n)| (*l, *n));
                                        ui.checkbox(selected, "");
                                        ui.label(label);
                                        if numeric {
                                            ui.add_enabled(
                                                *selected,
                                                egui::Checkbox::new(total, "Sum"),
                                            );
                                        } else {
                                            ui.label("—");
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label("Group by:");
                        egui::ComboBox::from_id_salt("sched-group-by")
                            .selected_text(if self.tables.builder.group_by.is_empty() {
                                "None"
                            } else {
                                self.tables.builder.group_by.as_str()
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.tables.builder.group_by,
                                    String::new(),
                                    "None",
                                );
                                for (token, selected, _) in &self.tables.builder.columns {
                                    if *selected {
                                        ui.selectable_value(
                                            &mut self.tables.builder.group_by,
                                            token.clone(),
                                            token.as_str(),
                                        );
                                    }
                                }
                            });
                        ui.add_space(12.0);
                        ui.label("Sort by:");
                        egui::ComboBox::from_id_salt("sched-sort-by")
                            .selected_text(if self.tables.builder.sort_by.is_empty() {
                                "Default"
                            } else {
                                self.tables.builder.sort_by.as_str()
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.tables.builder.sort_by,
                                    String::new(),
                                    "Default",
                                );
                                for (token, selected, _) in &self.tables.builder.columns {
                                    if *selected {
                                        ui.selectable_value(
                                            &mut self.tables.builder.sort_by,
                                            token.clone(),
                                            token.as_str(),
                                        );
                                    }
                                }
                            });
                    });
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        if theme::button(
                            ui,
                            Kind::Primary,
                            "Save schedule",
                            !busy && !self.tables.builder.name.trim().is_empty(),
                        )
                        .clicked()
                        {
                            match self.tables.builder.build_json() {
                                Ok(json) => {
                                    save_schedule = Some((
                                        self.tables.builder.name.trim().to_owned(),
                                        Some(json),
                                    ));
                                }
                                Err(msg) => self.tables.note = Some(Err(msg)),
                            }
                        }
                        if theme::button(ui, Kind::Secondary, "Cancel", true).clicked() {
                            self.tables.builder.open = false;
                        }
                    });
                } else {
                    // Header bar of the active spreadsheet schedule.
                    ui.horizontal(|ui| {
                        let title = self
                            .tables
                            .data
                            .as_ref()
                            .map_or("Loading schedule…", |d| d.title.as_str());
                        ui.label(theme::bold(title, 16.0));
                        if let Some(data) = &self.tables.data {
                            ui.label(
                                RichText::new(format!("({} rows)", data.rows.len()))
                                    .size(11.5)
                                    .color(palette.muted),
                            );
                            if !data.group_headers.is_empty() {
                                ui.separator();
                                ui.selectable_value(
                                    &mut self.tables.show_groups,
                                    false,
                                    "Elements",
                                );
                                ui.selectable_value(
                                    &mut self.tables.show_groups,
                                    true,
                                    "Summary groups",
                                );
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::button(ui, Kind::Secondary, "← 3D Model", true).clicked() {
                                back_to_3d = true;
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new("Refresh"))
                                .clicked()
                            {
                                refresh = true;
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new("HTML"))
                                .on_hover_text("Export schedule to HTML")
                                .clicked()
                            {
                                export_fmt = Some(TableExportFormat::Html);
                            }
                            if ui
                                .add_enabled(!busy, egui::Button::new("CSV"))
                                .on_hover_text("Export schedule to CSV")
                                .clicked()
                            {
                                export_fmt = Some(TableExportFormat::Csv);
                            }
                            if theme::button(
                                ui,
                                Kind::Primary,
                                "Insert into drawing",
                                has_drawing && self.tables.data.is_some() && !busy,
                            )
                            .on_disabled_hover_text(
                                "Open a drawing from Project Browser → Drawings first",
                            )
                            .clicked()
                            {
                                insert_into_drawing = true;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(6.0);

                    if let Some(data) = &self.tables.data {
                        let use_groups = self.tables.show_groups && !data.group_headers.is_empty();
                        let headers = if use_groups {
                            &data.group_headers
                        } else {
                            &data.headers
                        };
                        let rows = if use_groups {
                            &data.group_rows
                        } else {
                            &data.rows
                        };
                        if rows.is_empty() {
                            ui.add_space(20.0);
                            ui.label(
                                RichText::new("No rows in this schedule for the current model.")
                                    .color(palette.muted),
                            );
                        } else {
                            egui::ScrollArea::both()
                                .id_salt("schedule-sheet-grid")
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    egui::Frame::new()
                                        .fill(palette.surface)
                                        .stroke(egui::Stroke::new(1.0, palette.rule))
                                        .corner_radius(4)
                                        .inner_margin(egui::Margin::same(10))
                                        .show(ui, |ui| {
                                            egui::Grid::new("tables-data-grid")
                                                .num_columns(headers.len().max(1))
                                                .striped(true)
                                                .spacing(vec2(20.0, 7.0))
                                                .show(ui, |ui| {
                                                    for h in headers {
                                                        ui.label(
                                                            RichText::new(h)
                                                                .size(11.5)
                                                                .strong()
                                                                .color(palette.muted),
                                                        );
                                                    }
                                                    ui.end_row();
                                                    for row in rows {
                                                        for cell in row {
                                                            ui.label(cell);
                                                        }
                                                        ui.end_row();
                                                    }
                                                    if !use_groups
                                                        && let Some(totals) = &data.totals
                                                    {
                                                        for cell in totals {
                                                            ui.label(RichText::new(cell).strong());
                                                        }
                                                        ui.end_row();
                                                    }
                                                });
                                        });
                                });
                        }
                    } else if busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Reading model schedule…");
                        });
                    }
                }
            });

        if back_to_3d {
            self.drawing_workspace.mode = WorkspaceMode::Model3D;
        }
        if refresh {
            self.tables_load_catalog();
            self.tables_query_active();
        }
        if let Some((name, template)) = save_schedule {
            self.tables_save_schedule(name, template);
        }
        if let Some(fmt) = export_fmt {
            self.tables_export(fmt);
        }
        if insert_into_drawing {
            self.insert_active_table_into_drawing();
        }
    }

    /// Native right-side Inspector while in `WorkspaceMode::Schedule`.
    pub(crate) fn schedule_inspector(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        let busy = self.tables.busy();
        let has_drawing = self.drawing_workspace.has_canvas();
        let mut export_fmt: Option<TableExportFormat> = None;
        let mut insert_into_drawing = false;
        let mut open_builder = false;
        let mut refresh = false;

        ui.label(theme::bold("Schedule properties", 14.0));
        ui.add_space(6.0);
        if let Some(data) = &self.tables.data {
            kit::section(ui, "sched-summary", "Summary", true, |ui| {
                egui::Grid::new("schedule-inspector-summary")
                    .num_columns(2)
                    .spacing(vec2(12.0, 5.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new("Title").color(palette.muted));
                        ui.label(&data.title);
                        ui.end_row();
                        ui.label(RichText::new("Rows").color(palette.muted));
                        ui.label(data.rows.len().to_string());
                        ui.end_row();
                        ui.label(RichText::new("Columns").color(palette.muted));
                        ui.label(data.headers.len().to_string());
                        ui.end_row();
                    });
            });
        }
        kit::section(ui, "sched-place", "Place on drawing", true, |ui| {
            if theme::button(
                ui,
                Kind::Primary,
                "Insert into open drawing",
                has_drawing && self.tables.data.is_some() && !busy,
            )
            .clicked()
            {
                insert_into_drawing = true;
            }
            if !has_drawing {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Open any drawing from Project Browser → Drawings to place this table directly on the sheet.")
                        .size(11.0)
                        .color(palette.muted),
                );
            }
        });
        kit::section(ui, "sched-export", "Export", true, |ui| {
            self.ensure_tables_export_dir();
            ui.label(RichText::new("Folder").size(11.0).color(palette.muted));
            ui.add(
                egui::TextEdit::singleline(&mut self.tables.export_dir)
                    .desired_width(ui.available_width()),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if theme::button(ui, Kind::Secondary, "Export CSV", !busy).clicked() {
                    export_fmt = Some(TableExportFormat::Csv);
                }
                if theme::button(ui, Kind::Secondary, "Export HTML", !busy).clicked() {
                    export_fmt = Some(TableExportFormat::Html);
                }
            });
        });
        kit::section(ui, "sched-templates", "Templates", true, |ui| {
            ui.horizontal(|ui| {
                if theme::button(
                    ui,
                    Kind::Secondary,
                    "+ New schedule",
                    !self.source.read_only() && !busy,
                )
                .clicked()
                {
                    open_builder = true;
                }
                if theme::button(ui, Kind::Secondary, "Refresh", !busy).clicked() {
                    refresh = true;
                }
            });
        });
        if let Some(note) = &self.tables.note {
            ui.add_space(6.0);
            match note {
                Ok(msg) => {
                    ui.label(RichText::new(msg).size(11.0).color(palette.muted));
                }
                Err(msg) => {
                    ui.colored_label(palette.error, msg);
                }
            }
        }

        if open_builder {
            self.tables.builder.open = true;
        }
        if refresh {
            self.tables_load_catalog();
            self.tables_query_active();
        }
        if let Some(fmt) = export_fmt {
            self.tables_export(fmt);
        }
        if insert_into_drawing {
            self.insert_active_table_into_drawing();
        }
    }
}
