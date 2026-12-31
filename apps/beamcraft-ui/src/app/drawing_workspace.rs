// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Native full-screen Drawing Mode combining Tekla Structures and Revit workflows (#847):
//! - Project Browser integration (Single-part W, Assembly A, General Arrangement GA)
//! - Full-screen 2D CAD sheet canvas in the central work area (no floating popups)
//! - Contextual Drawing Ribbon (Drawing | Views | Annotate) and native right-side Inspector
//! - Direct manipulation: drag views (with align guides), tables, dimensions and leader marks
//! - Supports beams, columns AND plates, sections with cut contours, details, tables, SVG/PDF.

use super::App;
use crate::command;
use crate::kit;
use crate::theme::{self, Icon, Kind, Palette};
use crate::tools::ToolError;
use beamcraft_commands::drawing::extras::{
    DimOrientation, DrawingExtras, DrawingKind, DrawingMark, DrawingTable, DrawingTableScope,
    DrawingTableSource, MarkFrame, SectionCallout, ViewDimension, dimension_geometry,
};
use beamcraft_commands::drawing::operations::{Format, ViewOrigin};
use beamcraft_commands::worker::{
    self, CanvasDrafting, CanvasLayer, CanvasPartInfo, CanvasView, CanvasViewKind,
    CreateDrawingRequest, DrawingCanvas, DrawingChange, DrawingSheetExport, DrawingSummary,
    EditDrawing, EditableDetail, EditableSection, EditableView, Paper, RefreshDrawingRequest,
    SaveDrawingDrafting, SaveDrawingExtras, SaveDrawingViews,
};
use beamcraft_engine::drawing::sheet::{TITLE_BLOCK_HEIGHT_MM, TITLE_BLOCK_WIDTH_MM};
use beamcraft_host::control::Cancellation;
use beamcraft_model::drawing::Freshness;
use beamcraft_model::id::{DraftingEntityId, DrawingViewId, ElementId};
use beamcraft_model::sheet::{DEFAULT_FRAME_INSET_MM, Sheet};
use egui::{Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

const SIZES: [Sheet; 5] = [Sheet::A4, Sheet::A3, Sheet::A2, Sheet::A1, Sheet::A0];
const SCALES: &[f64] = &[5.0, 10.0, 15.0, 20.0, 25.0, 50.0, 75.0, 100.0, 200.0];
const ALIGN_TOL_MM: f64 = 1.0;

/// Which full-screen workspace owns the central area and contextual UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum WorkspaceMode {
    /// Standard 3D structural model viewports.
    #[default]
    Model3D,
    /// Full-screen 2D Drawing Sheet editor.
    Drawing,
    /// Full-screen Schedule / BOM table view.
    Schedule,
}

/// Active ribbon tab while in `WorkspaceMode::Drawing`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DrawingRibbonTab {
    #[default]
    Drawing,
    Views,
    Annotate,
}

/// Active interactive tool in the 2D Drawing Sheet canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DrawTool {
    #[default]
    Select,
    AddView,
    AddSection,
    AddDetail,
    DimHorizontal,
    DimVertical,
    DimAligned,
    AddMark,
    InsertTable,
    DraftLine,
    DraftRect,
    DraftCircle,
    DraftText,
}

impl DrawTool {
    pub(crate) fn prompt(self, step: &ToolStep) -> &'static str {
        match self {
            Self::Select => {
                "Select or drag views, dimensions, marks and tables. Middle/right drag pans, scroll zooms, F fits, Del deletes."
            }
            Self::AddView => "Click on the sheet where you want to place the new view.",
            Self::AddSection => match step {
                ToolStep::Idle => {
                    "Section (1/3): Click the first point of the cut line across a view."
                }
                ToolStep::Point1 { .. } => {
                    "Section (2/3): Click the second point of the cut line across the view."
                }
                ToolStep::SectionPlace { .. } => {
                    "Section (3/3): Click on the sheet where to place the section view."
                }
                _ => "Click to define the section cut line.",
            },
            Self::AddDetail => match step {
                ToolStep::Idle => {
                    "Detail (1/3): Click the detail circle centre on a primary or placed view."
                }
                ToolStep::Point1 { .. } => {
                    "Detail (2/3): Click the outer radius of the detail region."
                }
                ToolStep::DetailPlace { .. } => {
                    "Detail (3/3): Click on the sheet where to place the magnified detail view."
                }
                _ => "Click to define the detail region.",
            },
            Self::DimHorizontal | Self::DimVertical | Self::DimAligned => match step {
                ToolStep::Idle => {
                    "Dimension (1/3): Click the first point on a view (snaps to steel vertices)."
                }
                ToolStep::Point1 { .. } => {
                    "Dimension (2/3): Click the second point on the same view."
                }
                ToolStep::DimOffset { .. } => {
                    "Dimension (3/3): Click where to position the dimension line."
                }
                _ => "Click two vertices on a view to place a dimension.",
            },
            Self::AddMark => match step {
                ToolStep::Idle => "Part mark (1/2): Click a steel part inside any view.",
                ToolStep::MarkPlace { .. } => {
                    "Part mark (2/2): Click where to place the mark label and leader."
                }
                _ => "Click a part to place a mark.",
            },
            Self::InsertTable => "Click on the sheet to place the top-left corner of the table.",
            Self::DraftLine => match step {
                ToolStep::Idle => "Line: Click start point on the sheet.",
                _ => "Line: Click end point on the sheet.",
            },
            Self::DraftRect => match step {
                ToolStep::Idle => "Rectangle: Click first corner on the sheet.",
                _ => "Rectangle: Click opposite corner on the sheet.",
            },
            Self::DraftCircle => match step {
                ToolStep::Idle => "Circle: Click centre point on the sheet.",
                _ => "Circle: Click radius point on the sheet.",
            },
            Self::DraftText => "Text: Click on the sheet where to place the label.",
        }
    }
}

/// Multi-step interactive placement state on the 2D canvas.
#[derive(Debug, Clone, Default)]
pub(crate) enum ToolStep {
    #[default]
    Idle,
    Point1 {
        view_id: Option<DrawingViewId>,
        paper_mm: [f64; 2],
    },
    SectionPlace {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
        side: String,
        arrow_side: f64,
    },
    DetailPlace {
        parent_view_id: DrawingViewId,
        center_paper_mm: [f64; 2],
        radius_mm: f64,
    },
    DimOffset {
        view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
    },
    MarkPlace {
        view_id: DrawingViewId,
        element_id: Option<ElementId>,
        anchor_paper_mm: [f64; 2],
        suggested_text: String,
    },
}

/// Currently selected object on the 2D drawing sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SheetSelection {
    View(DrawingViewId),
    Table(String),
    Dimension(String),
    Mark(String),
}

/// Template format for newly placed part marks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum MarkTemplate {
    #[default]
    MarkAndProfile,
    MarkOnly,
    MarkProfileMaterial,
    Custom,
}

impl MarkTemplate {
    fn label(self) -> &'static str {
        match self {
            Self::MarkOnly => "Mark (B1)",
            Self::MarkAndProfile => "Mark - Profile",
            Self::MarkProfileMaterial => "Mark - Profile - Mat",
            Self::Custom => "Custom text",
        }
    }

    fn format_part(self, part: Option<&CanvasPartInfo>, custom: &str) -> String {
        if self == Self::Custom {
            return custom.to_owned();
        }
        let Some(p) = part else {
            return if custom.is_empty() {
                "MARK".to_owned()
            } else {
                custom.to_owned()
            };
        };
        let mark = p.mark.as_deref().unwrap_or(p.name.as_str());
        match self {
            Self::MarkOnly => mark.to_owned(),
            Self::MarkAndProfile => {
                if p.profile.is_empty() {
                    mark.to_owned()
                } else {
                    format!("{mark} - {}", p.profile)
                }
            }
            Self::MarkProfileMaterial => {
                let mut out = mark.to_owned();
                if !p.profile.is_empty() {
                    out.push_str(" - ");
                    out.push_str(&p.profile);
                }
                if !p.material.is_empty() {
                    out.push_str(" - ");
                    out.push_str(&p.material);
                }
                out
            }
            Self::Custom => custom.to_owned(),
        }
    }
}

/// Form state for creating a new drawing in the right-side Inspector (`Bench::CreateDrawing`).
pub(crate) struct CreateForm {
    pub(crate) kind: DrawingKind,
    pub(crate) name: String,
    pub(crate) assembly_name: Option<String>,
    pub(crate) element_ids: Vec<ElementId>,
    pub(crate) plane: String,
    pub(crate) sheet_size: Sheet,
    pub(crate) scale: String,
    pub(crate) project: String,
    pub(crate) author: String,
    pub(crate) include_second_view: bool,
    pub(crate) include_part_list: bool,
}

impl Default for CreateForm {
    fn default() -> Self {
        Self {
            kind: DrawingKind::SinglePart,
            name: "PART 1".into(),
            assembly_name: None,
            element_ids: Vec::new(),
            plane: "front".into(),
            sheet_size: Sheet::A3,
            scale: "Auto".into(),
            project: "BEAMCRAFT".into(),
            author: "ENGINEER".into(),
            include_second_view: true,
            include_part_list: true,
        }
    }
}

enum WorkspaceReply {
    List(Vec<DrawingSummary>),
    Canvas(Box<DrawingCanvas>, Option<String>),
    Exported(Format, PathBuf, usize),
    Deleted,
}

enum CanvasDrag {
    Pan {
        last_screen: Pos2,
    },
    MoveView {
        id: DrawingViewId,
        grab_paper: [f64; 2],
        start_origin: [f64; 2],
    },
    MoveTable {
        id: String,
        grab_paper: [f64; 2],
        start_origin: [f64; 2],
    },
    MoveDim {
        id: String,
        a_paper: [f64; 2],
        b_paper: [f64; 2],
        orientation: DimOrientation,
    },
    MoveMark {
        id: String,
        grab_paper: [f64; 2],
        start_rel: [f64; 2],
    },
}

/// Unified Drawing & Workspace Mode controller.
pub(crate) struct DrawingWorkspace {
    /// Active full-screen mode (`Model3D`, `Drawing`, `Schedule`).
    pub(crate) mode: WorkspaceMode,
    /// Active ribbon tab while in `WorkspaceMode::Drawing`.
    pub(crate) ribbon_tab: DrawingRibbonTab,
    /// Search query in the left Project Browser `Drawings` tab.
    pub(crate) browser_search: String,
    /// Whether the project drawing list has been loaded at least once.
    pub(crate) list_loaded: bool,
    /// Project drawings list.
    pub(crate) list: Vec<DrawingSummary>,
    /// Create drawing inspector form state.
    pub(crate) create: CreateForm,
    /// Currently open drawing canvas.
    pub(crate) canvas: Option<DrawingCanvas>,
    /// Active interactive tool on the 2D canvas.
    pub(crate) tool: DrawTool,
    /// Current multi-click tool step.
    pub(crate) step: ToolStep,
    /// Selected canvas object.
    pub(crate) selected: Option<SheetSelection>,
    /// Camera zoom in screen pixels per paper mm.
    pub(crate) zoom_px_per_mm: f32,
    /// Camera pan offset (paper mm at canvas centre).
    pub(crate) pan_paper_mm: [f64; 2],
    /// Whether camera should auto-fit the sheet on the next frame.
    pub(crate) fit_next: bool,
    drag: Option<CanvasDrag>,
    pending_view_move: Option<(DrawingViewId, [f64; 2])>,
    pending_table_move: Option<(String, [f64; 2])>,
    pending_dim_offset: Option<(String, f64)>,
    pending_mark_pos: Option<(String, [f64; 2])>,
    /// Tool settings.
    pub(crate) new_view_plane: String,
    pub(crate) new_view_scale: f64,
    pub(crate) new_view_title: String,
    pub(crate) section_label: String,
    pub(crate) section_scale: f64,
    pub(crate) section_flip: bool,
    pub(crate) detail_label: String,
    pub(crate) detail_scale: f64,
    pub(crate) mark_template: MarkTemplate,
    pub(crate) mark_custom_text: String,
    pub(crate) mark_frame: MarkFrame,
    pub(crate) dim_decimals: u8,
    pub(crate) dim_prefix: String,
    pub(crate) table_source: DrawingTableSource,
    pub(crate) table_scope: DrawingTableScope,
    pub(crate) draft_text: String,
    /// Sheet furniture edit form synced from the open canvas.
    pub(crate) sheet_size: Sheet,
    pub(crate) sheet_frame: String,
    pub(crate) sheet_project: String,
    pub(crate) sheet_author: String,
    /// Export destination folder.
    pub(crate) export_dir: String,
    /// Status note shown in the main status bar.
    pub(crate) note: Option<Result<String, String>>,
    list_job: Option<Receiver<Result<WorkspaceReply, ToolError>>>,
    edit_job: Option<Receiver<Result<WorkspaceReply, ToolError>>>,
    queued_table: Option<DrawingTable>,
}

impl DrawingWorkspace {
    pub(crate) fn new() -> Self {
        Self {
            mode: WorkspaceMode::Model3D,
            ribbon_tab: DrawingRibbonTab::Drawing,
            browser_search: String::new(),
            list_loaded: false,
            list: Vec::new(),
            create: CreateForm::default(),
            canvas: None,
            tool: DrawTool::Select,
            step: ToolStep::Idle,
            selected: None,
            zoom_px_per_mm: 2.0,
            pan_paper_mm: [148.5, 210.0],
            fit_next: true,
            drag: None,
            pending_view_move: None,
            pending_table_move: None,
            pending_dim_offset: None,
            pending_mark_pos: None,
            new_view_plane: "top".into(),
            new_view_scale: 20.0,
            new_view_title: "TOP VIEW".into(),
            section_label: "A".into(),
            section_scale: 20.0,
            section_flip: false,
            detail_label: "DETAIL A".into(),
            detail_scale: 10.0,
            mark_template: MarkTemplate::MarkAndProfile,
            mark_custom_text: String::new(),
            mark_frame: MarkFrame::Underline,
            dim_decimals: 0,
            dim_prefix: String::new(),
            table_source: DrawingTableSource::PartList,
            table_scope: DrawingTableScope::DrawingElements,
            draft_text: "NOTE".into(),
            sheet_size: Sheet::A3,
            sheet_frame: "10".into(),
            sheet_project: "BEAMCRAFT".into(),
            sheet_author: "ENGINEER".into(),
            export_dir: String::new(),
            note: None,
            list_job: None,
            edit_job: None,
            queued_table: None,
        }
    }

    pub(crate) fn has_canvas(&self) -> bool {
        self.canvas.is_some()
    }

    pub(crate) fn busy(&self) -> bool {
        self.edit_job.is_some()
    }

    pub(crate) fn in_drawing(&self) -> bool {
        self.mode == WorkspaceMode::Drawing && self.canvas.is_some()
    }

    pub(crate) fn in_schedule(&self) -> bool {
        self.mode == WorkspaceMode::Schedule
    }

    /// Queues a table built in the Schedules workspace to be placed on the open drawing.
    pub(crate) fn insert_table(&mut self, table: DrawingTable) {
        self.queued_table = Some(table);
        if self.canvas.is_some() {
            self.mode = WorkspaceMode::Drawing;
        }
    }

    fn sync_from_canvas(&mut self, canvas: &DrawingCanvas) {
        if let Some(paper) = &canvas.head.furniture {
            self.sheet_size = paper.size;
            self.sheet_frame = format!("{}", paper.frame_inset_mm);
            self.sheet_project.clone_from(&paper.project);
            self.sheet_author.clone_from(&paper.author);
        }
        let next_idx = canvas.extras.section_callouts.len();
        let letter = char::from(b'A' + (next_idx as u8 % 26));
        self.section_label = letter.to_string();
        self.detail_label = format!(
            "DETAIL {}",
            char::from(b'A' + (canvas.head.details.len() as u8 % 26))
        );
        self.new_view_scale = canvas.head.primary.scale_denominator;
        self.section_scale = canvas.head.primary.scale_denominator;
        self.detail_scale = (canvas.head.primary.scale_denominator * 0.5).max(1.0);
    }
}

impl App {
    /// Switches left Project Browser to the `Drawings` tab and refreshes the list.
    pub(crate) fn focus_drawings_browser(&mut self) {
        self.views.tab = crate::views::BrowserTab::Drawings;
        self.ensure_drawing_export_dir();
        self.drawings_refresh_list();
    }

    /// Prepares the native Create Drawing inspector panel (`Bench::CreateDrawing`) from the
    /// current 3D selection / assembly / model.
    pub(crate) fn start_create_drawing(&mut self, kind: DrawingKind) {
        self.drawing_workspace.mode = WorkspaceMode::Model3D;
        self.views.tab = crate::views::BrowserTab::Drawings;
        self.ensure_drawing_export_dir();
        self.drawings_refresh_list();

        let project_name = self
            .source
            .store
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("BEAMCRAFT")
            .to_uppercase();
        let author_name = self
            .source
            .author
            .as_deref()
            .unwrap_or("ENGINEER")
            .to_uppercase();

        let (element_ids, suggested_name, assembly_name) = match kind {
            DrawingKind::SinglePart => {
                let ids: Vec<ElementId> = self
                    .selection_ids()
                    .iter()
                    .filter_map(|s| ElementId::parse(s).ok())
                    .collect();
                let label = ids
                    .first()
                    .and_then(|id| self.grid_scene.part_marks.get(id).cloned())
                    .map(|m| format!("PART {m}"))
                    .unwrap_or_else(|| format!("PART {}", self.drawing_workspace.list.len() + 1));
                (ids, label, None)
            }
            DrawingKind::Assembly => {
                let sel = self.selection_ids();
                let asm = self.shown_assembly().cloned().or_else(|| {
                    sel.first()
                        .and_then(|id| self.assembly_for_part(id))
                        .cloned()
                });
                if let Some(row) = asm {
                    let ids: Vec<ElementId> = row
                        .main
                        .iter()
                        .chain(row.parts.iter())
                        .filter_map(|s| ElementId::parse(s).ok())
                        .collect();
                    let label = row
                        .mark
                        .as_deref()
                        .map(|m| format!("ASSEMBLY {m}"))
                        .unwrap_or_else(|| format!("ASSEMBLY {}", row.name.to_uppercase()));
                    (ids, label, Some(row.name))
                } else {
                    let ids: Vec<ElementId> = sel
                        .iter()
                        .filter_map(|s| ElementId::parse(s).ok())
                        .collect();
                    (
                        ids,
                        format!("ASSEMBLY {}", self.drawing_workspace.list.len() + 1),
                        None,
                    )
                }
            }
            DrawingKind::GeneralArrangement => {
                let ids: Vec<ElementId> = self
                    .selection_ids()
                    .iter()
                    .filter_map(|s| ElementId::parse(s).ok())
                    .collect();
                (
                    ids,
                    format!("GA PLAN {}", self.drawing_workspace.list.len() + 1),
                    None,
                )
            }
        };

        self.drawing_workspace.create = CreateForm {
            kind,
            name: suggested_name,
            assembly_name,
            element_ids,
            plane: if kind == DrawingKind::GeneralArrangement {
                "top".into()
            } else {
                "front".into()
            },
            sheet_size: if kind == DrawingKind::SinglePart {
                Sheet::A4
            } else {
                Sheet::A3
            },
            scale: "Auto".into(),
            project: project_name,
            author: author_name,
            include_second_view: kind != DrawingKind::GeneralArrangement,
            include_part_list: true,
        };
        self.set_bench(super::workbench::Bench::CreateDrawing);
    }

    /// Native right-side Inspector panel for `Bench::CreateDrawing`.
    pub(crate) fn create_drawing_panel(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        ui.set_max_width(ui.available_width());
        let heading = format!("New {} drawing", self.drawing_workspace.create.kind.label());
        kit::type_box(ui, Icon::Sheet, &heading);

        let selected_3d: Vec<ElementId> = self
            .selection_ids()
            .iter()
            .filter_map(|s| ElementId::parse(s).ok())
            .collect();
        let column_ids: Vec<ElementId> = self
            .loaded
            .as_ref()
            .map(|l| {
                l.snapshot
                    .elements()
                    .iter()
                    .filter(|e| e.kind == beamcraft_engine::ElementKind::Column)
                    .map(|e| e.id)
                    .collect()
            })
            .unwrap_or_default();
        let beam_ids: Vec<ElementId> = self
            .loaded
            .as_ref()
            .map(|l| {
                l.snapshot
                    .elements()
                    .iter()
                    .filter(|e| e.kind == beamcraft_engine::ElementKind::Beam)
                    .map(|e| e.id)
                    .collect()
            })
            .unwrap_or_default();

        let form = &mut self.drawing_workspace.create;
        kit::section(ui, "cr-drw", "Type & Scope", true, |ui| {
            kit::prop_row(ui, "Kind", |ui| {
                egui::ComboBox::from_id_salt("cr-drw-kind")
                    .width(ui.available_width())
                    .selected_text(form.kind.label())
                    .show_ui(ui, |ui| {
                        for k in [
                            DrawingKind::SinglePart,
                            DrawingKind::Assembly,
                            DrawingKind::GeneralArrangement,
                        ] {
                            ui.selectable_value(&mut form.kind, k, k.label());
                        }
                    });
            });
            let scope_text = if form.element_ids.is_empty() {
                "All parts in model".to_owned()
            } else if let Some(asm) = &form.assembly_name {
                format!("{asm} ({} parts)", form.element_ids.len())
            } else {
                format!("{} part(s)", form.element_ids.len())
            };
            kit::prop_info(ui, "Scope", Some(&scope_text), "—");
            if form.kind == DrawingKind::GeneralArrangement {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .small_button("All parts")
                        .on_hover_text("Include all beams, columns and plates in the model")
                        .clicked()
                    {
                        form.element_ids.clear();
                        form.assembly_name = None;
                    }
                    if ui
                        .add_enabled(
                            !selected_3d.is_empty(),
                            egui::Button::new(format!("Selected ({})", selected_3d.len())).small(),
                        )
                        .on_hover_text("Use currently selected elements in 3D")
                        .clicked()
                    {
                        form.element_ids = selected_3d.clone();
                        form.assembly_name = None;
                    }
                    if ui
                        .add_enabled(
                            !column_ids.is_empty(),
                            egui::Button::new(format!("Columns ({})", column_ids.len())).small(),
                        )
                        .on_hover_text("Columns plan (all columns in model)")
                        .clicked()
                    {
                        form.element_ids = column_ids.clone();
                        form.assembly_name = None;
                        form.plane = "top".into();
                        form.name = "COLUMNS PLAN".into();
                    }
                    if ui
                        .add_enabled(
                            !beam_ids.is_empty(),
                            egui::Button::new(format!("Beams ({})", beam_ids.len())).small(),
                        )
                        .on_hover_text("Framing / roof beams plan (all beams in model)")
                        .clicked()
                    {
                        form.element_ids = beam_ids.clone();
                        form.assembly_name = None;
                        form.plane = "top".into();
                        form.name = "BEAMS PLAN".into();
                    }
                });
            }
            super::field(ui, "Drawing name", &mut form.name);
        });

        kit::section(ui, "cr-drw", "Sheet & Primary View", true, |ui| {
            kit::prop_row(ui, "Sheet size", |ui| {
                egui::ComboBox::from_id_salt("cr-drw-sheet")
                    .width(ui.available_width())
                    .selected_text(form.sheet_size.as_str().to_uppercase())
                    .show_ui(ui, |ui| {
                        for s in SIZES {
                            ui.selectable_value(&mut form.sheet_size, s, s.as_str().to_uppercase());
                        }
                    });
            });
            kit::prop_row(ui, "Primary view", |ui| {
                egui::ComboBox::from_id_salt("cr-drw-plane")
                    .width(ui.available_width())
                    .selected_text(form.plane.as_str())
                    .show_ui(ui, |ui| {
                        for (tok, lbl) in
                            [("front", "Front"), ("top", "Top / Plan"), ("right", "Side")]
                        {
                            ui.selectable_value(&mut form.plane, tok.to_owned(), lbl);
                        }
                    });
            });
            super::field(ui, "Scale", &mut form.scale);
            kit::prop_row(ui, "Views", |ui| {
                ui.checkbox(&mut form.include_second_view, "Add second view");
            });
            kit::prop_row(ui, "Table", |ui| {
                ui.checkbox(&mut form.include_part_list, "Insert Part List");
            });
        });

        kit::section(ui, "cr-drw", "Title Block", true, |ui| {
            super::field(ui, "Project", &mut form.project);
            super::field(ui, "Author", &mut form.author);
        });

        if let Some(Err(msg)) = &self.drawing_workspace.note {
            ui.add_space(4.0);
            ui.colored_label(palette.error, msg);
        }
    }

    /// Bottom action bar for `Bench::CreateDrawing`.
    pub(crate) fn create_drawing_actions(&mut self, ui: &mut Ui) {
        let busy = self.drawing_workspace.busy() || self.other_command_running();
        let ready = !busy && !self.drawing_workspace.create.name.trim().is_empty();
        let done = kit::actions(ui, "Create & Open", ready, "Cancel", busy);
        if done.primary {
            self.submit_create_drawing();
        }
        if done.cancel {
            self.set_bench(super::workbench::Bench::Select);
        }
    }

    /// Renders the `Drawings` tab inside the native left Project Browser (Revit + Tekla).
    pub(crate) fn drawings_browser_tab(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        if !self.drawing_workspace.list_loaded && self.drawing_workspace.list_job.is_none() {
            self.drawing_workspace.list_loaded = true;
            self.drawings_refresh_list();
        }
        let busy = self.drawing_workspace.busy();
        let mut create_kind: Option<DrawingKind> = None;
        let mut open_dir: Option<PathBuf> = None;
        let mut delete_dir: Option<PathBuf> = None;
        let mut refresh_list = false;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            kit::search_field(
                ui,
                &mut self.drawing_workspace.browser_search,
                "Search drawings",
                48.0,
            );
            let add = theme::icon_button(ui, Icon::NewView, "Create drawing", !busy);
            egui::Popup::menu(&add).show(|ui| {
                if ui.button("Single-part drawing (W)").clicked() {
                    create_kind = Some(DrawingKind::SinglePart);
                    ui.close();
                }
                if ui.button("Assembly drawing (A)").clicked() {
                    create_kind = Some(DrawingKind::Assembly);
                    ui.close();
                }
                if ui.button("General arrangement (GA)").clicked() {
                    create_kind = Some(DrawingKind::GeneralArrangement);
                    ui.close();
                }
            });
            if theme::icon_button(ui, Icon::Refresh, "Refresh drawings list", !busy).clicked() {
                refresh_list = true;
            }
        });
        ui.add_space(6.0);

        let query = self.drawing_workspace.browser_search.trim().to_lowercase();
        let open_path = self
            .drawing_workspace
            .canvas
            .as_ref()
            .map(|c| c.directory.clone());
        let list = self.drawing_workspace.list.clone();

        if list.is_empty() {
            ui.label(
                RichText::new("No drawings yet.")
                    .size(11.5)
                    .color(palette.muted),
            );
            ui.add_space(6.0);
            for (kind, label) in [
                (DrawingKind::SinglePart, "+ Single-part (W)"),
                (DrawingKind::Assembly, "+ Assembly (A)"),
                (DrawingKind::GeneralArrangement, "+ GA drawing"),
            ] {
                if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                    create_kind = Some(kind);
                }
            }
        } else {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (kind, folder_label) in [
                        (DrawingKind::SinglePart, "Single-part (W)"),
                        (DrawingKind::Assembly, "Assembly (A)"),
                        (DrawingKind::GeneralArrangement, "General arrangement (GA)"),
                    ] {
                        let items: Vec<&DrawingSummary> = list
                            .iter()
                            .filter(|d| {
                                d.kind == kind
                                    && (query.is_empty() || d.name.to_lowercase().contains(&query))
                            })
                            .collect();
                        let header = format!("{folder_label} ({})", items.len());
                        egui::CollapsingHeader::new(
                            RichText::new(header)
                                .size(11.5)
                                .strong()
                                .color(palette.text),
                        )
                        .id_salt(("drw-folder", kind.badge()))
                        .default_open(true)
                        .show(ui, |ui| {
                            if items.is_empty() {
                                ui.label(RichText::new("Empty").size(11.0).color(palette.muted));
                            }
                            for item in items {
                                let is_open = self.drawing_workspace.in_drawing()
                                    && open_path.as_ref() == Some(&item.directory);
                                let resp = draw_browser_item(
                                    ui,
                                    Icon::Sheet,
                                    &item.name,
                                    item.sheet_size
                                        .as_deref()
                                        .map(str::to_uppercase)
                                        .as_deref()
                                        .unwrap_or(""),
                                    item.freshness == Freshness::Stale,
                                    is_open,
                                );
                                if resp.clicked() || resp.double_clicked() {
                                    open_dir = Some(item.directory.clone());
                                }
                                resp.context_menu(|ui| {
                                    if ui.button("Open").clicked() {
                                        open_dir = Some(item.directory.clone());
                                        ui.close();
                                    }
                                    ui.separator();
                                    if ui.button("Delete drawing").clicked() {
                                        delete_dir = Some(item.directory.clone());
                                        ui.close();
                                    }
                                });
                            }
                        });
                    }
                });
        }

        if let Some(kind) = create_kind {
            self.start_create_drawing(kind);
        }
        if refresh_list {
            self.drawings_refresh_list();
        }
        if let Some(dir) = open_dir {
            self.open_drawing_dir(dir);
        }
        if let Some(dir) = delete_dir {
            self.delete_drawing_dir(dir);
        }
    }

    fn ensure_drawing_export_dir(&mut self) {
        if self.drawing_workspace.export_dir.is_empty() {
            self.drawing_workspace.export_dir = self
                .source
                .store
                .join("exports")
                .to_string_lossy()
                .into_owned();
        }
    }

    pub(crate) fn drawings_refresh_list(&mut self) {
        if self.source.read_only() || self.drawing_workspace.list_job.is_some() {
            return;
        }
        let store = self.source.store.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-drawings-list".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    let list = worker::list_project_drawings_at(&worker, store, &control)?;
                    Ok(WorkspaceReply::List(list))
                })();
                let _ = tx.send(result);
            });
        if spawned.is_ok() {
            self.drawing_workspace.list_job = Some(rx);
        }
    }

    fn spawn_drawing_edit(
        &mut self,
        work: impl FnOnce(&Path, &beamcraft_host::control::Control) -> Result<WorkspaceReply, ToolError>
        + Send
        + 'static,
    ) {
        if self.drawing_workspace.edit_job.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("beamcraft-drawing-workspace".into())
            .spawn(move || {
                let result = (|| {
                    let worker = command::model_worker()?;
                    let control = command::control_for(Cancellation::default())?;
                    work(&worker, &control)
                })();
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.drawing_workspace.edit_job = Some(rx);
                self.drawing_workspace.note = None;
            }
            Err(_) => {
                self.drawing_workspace.note =
                    Some(Err("Could not start drawing background task.".into()));
            }
        }
    }

    fn submit_create_drawing(&mut self) {
        let form = &self.drawing_workspace.create;
        let scale_denominator =
            if form.scale.trim().eq_ignore_ascii_case("auto") || form.scale.trim().is_empty() {
                None
            } else {
                let raw = form.scale.trim().trim_start_matches("1:");
                match raw.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= 1.0 => Some(v),
                    _ => {
                        self.drawing_workspace.note =
                            Some(Err("Enter Auto or a scale like 1:20 or 20.".into()));
                        return;
                    }
                }
            };
        let request = CreateDrawingRequest {
            store: self.source.store.clone(),
            actor: self.source.actor.clone(),
            name: form.name.clone(),
            kind: form.kind,
            assembly_name: form.assembly_name.clone(),
            element_ids: form.element_ids.clone(),
            plane: form.plane.clone(),
            sheet_size: form.sheet_size,
            scale_denominator,
            project: form.project.clone(),
            author: form.author.clone(),
            include_second_view: form.include_second_view,
            include_part_list: form.include_part_list,
        };
        self.set_bench(super::workbench::Bench::Select);
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::create_drawing_at(worker, request, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some("Drawing created.".into()),
            ))
        });
    }

    pub(crate) fn open_drawing_dir(&mut self, directory: PathBuf) {
        let model_store = Some(self.source.store.clone());
        self.drawing_workspace.mode = WorkspaceMode::Drawing;
        self.drawing_workspace.fit_next = true;
        self.drawing_workspace.selected = None;
        self.drawing_workspace.tool = DrawTool::Select;
        self.drawing_workspace.step = ToolStep::Idle;
        self.ensure_drawing_export_dir();
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::open_drawing_at(worker, directory, model_store, control)?;
            Ok(WorkspaceReply::Canvas(Box::new(canvas), None))
        });
    }

    fn refresh_open_drawing(
        &mut self,
        directory: PathBuf,
        expected: beamcraft_model::id::RevisionId,
    ) {
        let request = RefreshDrawingRequest {
            directory,
            model_store: self.source.store.clone(),
            expected,
            actor: self.source.actor.clone(),
        };
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::refresh_drawing_at(worker, request, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some("Drawing updated from live model.".into()),
            ))
        });
    }

    fn delete_drawing_dir(&mut self, directory: PathBuf) {
        let store = self.source.store.clone();
        if self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.directory == directory)
        {
            self.drawing_workspace.canvas = None;
            if self.drawing_workspace.mode == WorkspaceMode::Drawing {
                self.drawing_workspace.mode = WorkspaceMode::Model3D;
            }
        }
        self.spawn_drawing_edit(move |worker, control| {
            worker::delete_drawing_at(worker, store, directory, control)?;
            Ok(WorkspaceReply::Deleted)
        });
    }

    fn commit_view_origins(
        &mut self,
        directory: PathBuf,
        expected: beamcraft_model::id::RevisionId,
        origins: Vec<ViewOrigin>,
    ) {
        let model_store = Some(self.source.store.clone());
        let request = EditDrawing {
            directory: directory.clone(),
            expected,
            actor: self.source.actor.clone(),
            change: DrawingChange::MoveViews(origins),
        };
        self.spawn_drawing_edit(move |worker, control| {
            let _ = worker::edit_drawing_at(worker, request, control)?;
            let canvas = worker::open_drawing_at(worker, directory, model_store, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some("View moved.".into()),
            ))
        });
    }

    fn commit_sheet_spec(
        &mut self,
        directory: PathBuf,
        expected: beamcraft_model::id::RevisionId,
        paper: Paper,
    ) {
        let model_store = Some(self.source.store.clone());
        let request = EditDrawing {
            directory: directory.clone(),
            expected,
            actor: self.source.actor.clone(),
            change: DrawingChange::Sheet(Some(paper)),
        };
        self.spawn_drawing_edit(move |worker, control| {
            let _ = worker::edit_drawing_at(worker, request, control)?;
            let canvas = worker::open_drawing_at(worker, directory, model_store, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some("Sheet updated.".into()),
            ))
        });
    }

    fn commit_publish(&mut self, directory: PathBuf, expected: beamcraft_model::id::RevisionId) {
        let model_store = Some(self.source.store.clone());
        let request = EditDrawing {
            directory: directory.clone(),
            expected,
            actor: self.source.actor.clone(),
            change: DrawingChange::Publish,
        };
        self.spawn_drawing_edit(move |worker, control| {
            let head = worker::edit_drawing_at(worker, request, control)?;
            let canvas = worker::open_drawing_at(worker, directory, model_store, control)?;
            let msg = head.version.map_or_else(
                || "Published.".into(),
                |v| format!("Published version {v}."),
            );
            Ok(WorkspaceReply::Canvas(Box::new(canvas), Some(msg)))
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_views_and_extras(
        &mut self,
        directory: PathBuf,
        expected: beamcraft_model::id::RevisionId,
        views: Vec<EditableView>,
        sections: Vec<EditableSection>,
        details: Vec<EditableDetail>,
        extras: Option<DrawingExtras>,
        message: &'static str,
    ) {
        let request = SaveDrawingViews {
            directory,
            model_store: Some(self.source.store.clone()),
            expected,
            actor: self.source.actor.clone(),
            views,
            sections,
            details,
            extras,
        };
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::save_drawing_views_at(worker, request, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some(message.to_owned()),
            ))
        });
    }

    fn commit_extras(
        &mut self,
        directory: PathBuf,
        extras: DrawingExtras,
        refresh_tables: bool,
        message: &'static str,
    ) {
        let request = SaveDrawingExtras {
            directory,
            model_store: Some(self.source.store.clone()),
            extras,
            refresh_tables,
        };
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::save_drawing_extras_at(worker, request, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some(message.to_owned()),
            ))
        });
    }

    fn commit_drafting(
        &mut self,
        directory: PathBuf,
        expected: beamcraft_model::id::RevisionId,
        layers: Vec<CanvasLayer>,
        drafting: Vec<CanvasDrafting>,
        message: &'static str,
    ) {
        let request = SaveDrawingDrafting {
            directory,
            model_store: Some(self.source.store.clone()),
            expected,
            actor: self.source.actor.clone(),
            layers,
            drafting,
        };
        self.spawn_drawing_edit(move |worker, control| {
            let canvas = worker::save_drawing_drafting_at(worker, request, control)?;
            Ok(WorkspaceReply::Canvas(
                Box::new(canvas),
                Some(message.to_owned()),
            ))
        });
    }

    fn export_open_drawing(&mut self, format: Format) {
        self.ensure_drawing_export_dir();
        let Some(canvas) = &self.drawing_workspace.canvas else {
            return;
        };
        let base_dir = PathBuf::from(self.drawing_workspace.export_dir.trim());
        let _ = std::fs::create_dir_all(&base_dir);
        let slug: String = canvas
            .head
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-');
        let filename = if slug.is_empty() {
            format!("drawing.{}", format.as_str())
        } else {
            format!("{slug}.{}", format.as_str())
        };
        let destination = base_dir.join(filename);
        let dest_for_msg = destination.clone();
        let request = DrawingSheetExport {
            directory: canvas.directory.clone(),
            expected: canvas.head.revision_id,
            actor: self.source.actor.clone(),
            format,
            destination,
            publish_first: true,
        };
        self.spawn_drawing_edit(move |worker, control| {
            let bytes = worker::export_drawing_sheet_at(worker, request, control)?;
            Ok(WorkspaceReply::Exported(format, dest_for_msg, bytes))
        });
    }

    /// Polls background drawing workspace jobs and processes queued table insertions.
    pub(crate) fn poll_drawing_workspace(&mut self) {
        if let Some(rx) = &self.drawing_workspace.list_job {
            match rx.try_recv() {
                Ok(Ok(WorkspaceReply::List(list))) => {
                    self.drawing_workspace.list_job = None;
                    self.drawing_workspace.list = list;
                }
                Ok(Err(err)) => {
                    self.drawing_workspace.list_job = None;
                    self.drawing_workspace.note = Some(Err(err.to_string()));
                }
                Ok(_) => self.drawing_workspace.list_job = None,
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.drawing_workspace.list_job = None,
            }
        }
        if let Some(rx) = &self.drawing_workspace.edit_job {
            match rx.try_recv() {
                Ok(Ok(WorkspaceReply::Canvas(canvas, msg))) => {
                    self.drawing_workspace.edit_job = None;
                    let is_new_doc = self
                        .drawing_workspace
                        .canvas
                        .as_ref()
                        .is_none_or(|prev| prev.directory != canvas.directory);
                    self.drawing_workspace.sync_from_canvas(&canvas);
                    self.drawing_workspace.canvas = Some(*canvas);
                    self.drawing_workspace.mode = WorkspaceMode::Drawing;
                    if is_new_doc {
                        self.drawing_workspace.fit_next = true;
                    }
                    if let Some(text) = msg {
                        self.drawing_workspace.note = Some(Ok(text));
                    }
                    self.drawings_refresh_list();
                }
                Ok(Ok(WorkspaceReply::Exported(fmt, path, bytes))) => {
                    self.drawing_workspace.edit_job = None;
                    self.drawing_workspace.note = Some(Ok(format!(
                        "Exported {} ({bytes} bytes) → {}",
                        fmt.as_str().to_uppercase(),
                        path.display()
                    )));
                    self.drawings_refresh_list();
                }
                Ok(Ok(WorkspaceReply::Deleted)) => {
                    self.drawing_workspace.edit_job = None;
                    self.drawing_workspace.note = Some(Ok("Drawing deleted.".into()));
                    self.drawings_refresh_list();
                }
                Ok(Ok(WorkspaceReply::List(list))) => {
                    self.drawing_workspace.edit_job = None;
                    self.drawing_workspace.list = list;
                }
                Ok(Err(err)) => {
                    self.drawing_workspace.edit_job = None;
                    self.drawing_workspace.note = Some(Err(err.to_string()));
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.drawing_workspace.edit_job = None;
                    self.drawing_workspace.note =
                        Some(Err("Drawing task ended without a result.".into()));
                }
            }
        }
        if !self.drawing_workspace.busy()
            && let Some(mut table) = self.drawing_workspace.queued_table.take()
            && let Some(canvas) = self.drawing_workspace.canvas.clone()
        {
            let [sheet_w, sheet_h] = canvas
                .head
                .furniture
                .as_ref()
                .map_or([297.0, 420.0], |f| f.size.size_mm());
            let inset = canvas
                .head
                .furniture
                .as_ref()
                .map_or(DEFAULT_FRAME_INSET_MM, |f| f.frame_inset_mm);
            let x = (sheet_w - inset - table.total_width_mm() - 2.0).max(inset + 2.0);
            table.origin_mm = [((x * 10.0).round()) / 10.0, sheet_h - inset - 2.0];
            let mut extras = canvas.extras.clone();
            table.id = format!("tbl-{}", extras.tables.len() + 1);
            extras.tables.push(table);
            self.commit_extras(canvas.directory, extras, false, "Table inserted on sheet.");
        }
    }

    /// Slim Revit-style document tab strip at the top of the central area when a drawing
    /// or schedule is open, allowing 1-click switching between 3D Model, Drawing and Schedule.
    pub(crate) fn workspace_tabs_strip(&mut self, ui: &mut Ui) {
        let has_drawing = self.drawing_workspace.canvas.is_some();
        let has_schedule = self.tables.has_open_tab;
        if !has_drawing && !has_schedule {
            return;
        }
        let palette = Palette::current(ui);
        let mut next_mode = self.drawing_workspace.mode;
        let mut close_drawing = false;
        let mut close_schedule = false;

        egui::Frame::new()
            .fill(palette.head)
            .inner_margin(egui::Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let active_3d = self.drawing_workspace.mode == WorkspaceMode::Model3D;
                    if tab_pill(ui, Icon::ViewFrame, "3D Model", active_3d, false).0 {
                        next_mode = WorkspaceMode::Model3D;
                    }
                    if let Some(canvas) = &self.drawing_workspace.canvas {
                        let label =
                            format!("{} · {}", canvas.extras.kind.badge(), canvas.head.name);
                        let active = self.drawing_workspace.mode == WorkspaceMode::Drawing;
                        let (clicked, closed) = tab_pill(ui, Icon::Sheet, &label, active, true);
                        if clicked {
                            next_mode = WorkspaceMode::Drawing;
                        }
                        if closed {
                            close_drawing = true;
                        }
                    }
                    if has_schedule {
                        let label = self
                            .tables
                            .data
                            .as_ref()
                            .map_or("Schedule", |d| d.title.as_str());
                        let active = self.drawing_workspace.mode == WorkspaceMode::Schedule;
                        let (clicked, closed) = tab_pill(ui, Icon::Table, label, active, true);
                        if clicked {
                            next_mode = WorkspaceMode::Schedule;
                        }
                        if closed {
                            close_schedule = true;
                        }
                    }
                });
            });

        self.drawing_workspace.mode = next_mode;
        if close_drawing {
            self.drawing_workspace.canvas = None;
            if self.drawing_workspace.mode == WorkspaceMode::Drawing {
                self.drawing_workspace.mode = WorkspaceMode::Model3D;
            }
        }
        if close_schedule {
            self.tables.has_open_tab = false;
            if self.drawing_workspace.mode == WorkspaceMode::Schedule {
                self.drawing_workspace.mode = if self.drawing_workspace.canvas.is_some() {
                    WorkspaceMode::Drawing
                } else {
                    WorkspaceMode::Model3D
                };
            }
        }
    }

    /// Contextual Drawing Ribbon (shown in place of the 3D ribbon while in Drawing Mode).
    pub(crate) fn drawing_ribbon(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        let busy = self.drawing_workspace.busy();
        let mut action: Option<EditorAction> = None;
        let stale = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.head.freshness == Freshness::Stale);
        let auto_marks = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.extras.show_auto_marks);
        let has_sel = self.drawing_workspace.selected.is_some();

        egui::Panel::top("ribbon-families")
            .exact_size(28.0)
            .frame(
                egui::Frame::new()
                    .fill(palette.surface)
                    .inner_margin(egui::Margin::symmetric(12, 0)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if ui
                        .add(
                            egui::Button::new("Menu")
                                .frame(false)
                                .min_size(vec2(56.0, 26.0)),
                        )
                        .clicked()
                    {
                        self.menu_open = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("← 3D Model").color(theme::BRAND).strong(),
                            )
                            .frame(false)
                            .min_size(vec2(84.0, 26.0)),
                        )
                        .on_hover_text("Return to the 3D model workspace")
                        .clicked()
                    {
                        self.drawing_workspace.mode = WorkspaceMode::Model3D;
                    }
                    ui.separator();
                    for (tab, label) in [
                        (DrawingRibbonTab::Drawing, "Drawing"),
                        (DrawingRibbonTab::Views, "Views"),
                        (DrawingRibbonTab::Annotate, "Annotate"),
                    ] {
                        let response = ui.add(
                            egui::Button::new(label)
                                .frame(false)
                                .min_size(vec2(64.0, 26.0)),
                        );
                        if self.drawing_workspace.ribbon_tab == tab {
                            ui.painter().line_segment(
                                [response.rect.left_bottom(), response.rect.right_bottom()],
                                Stroke::new(2.0, theme::BRAND),
                            );
                        }
                        if response.clicked() {
                            self.drawing_workspace.ribbon_tab = tab;
                        }
                    }
                });
            });

        egui::Panel::top("model-ribbon")
            .exact_size(64.0)
            .frame(
                egui::Frame::new()
                    .fill(palette.surface)
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ui, |ui| {
                let bottom = ui.max_rect().bottom() + 2.0;
                let tool = self.drawing_workspace.tool;
                let mut set_tool: Option<DrawTool> = None;

                egui::ScrollArea::horizontal()
                    .id_salt("drw-ribbon-tools")
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let group = |ui: &mut Ui, name: &str, add: &mut dyn FnMut(&mut Ui)| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(3.0, 2.0);
                                    let row = ui.horizontal(|ui| add(ui));
                                    ui.allocate_ui_with_layout(
                                        vec2(row.response.rect.width(), 11.0),
                                        egui::Layout::top_down(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(name)
                                                    .size(9.5)
                                                    .color(palette.muted),
                                            );
                                        },
                                    );
                                });
                                ui.separator();
                            };

                            match self.drawing_workspace.ribbon_tab {
                                DrawingRibbonTab::Drawing => {
                                    group(ui, "Workspace", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Back,
                                            "3D Model",
                                            false,
                                            true,
                                        )
                                        .clicked()
                                        {
                                            self.drawing_workspace.mode = WorkspaceMode::Model3D;
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Select,
                                            "Select",
                                            tool == DrawTool::Select,
                                            true,
                                        )
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::Select);
                                        }
                                        if drw_tool_button(ui, Icon::Fit, "Fit sheet", false, true)
                                            .clicked()
                                        {
                                            self.drawing_workspace.fit_next = true;
                                        }
                                    });
                                    group(ui, "Model sync", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Refresh,
                                            if stale { "Update (!)" } else { "Update" },
                                            stale,
                                            !busy,
                                        )
                                        .on_hover_text("Refresh drawing views and tables from the live 3D model")
                                        .clicked()
                                        {
                                            action = Some(EditorAction::Refresh);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Shared,
                                            "Publish",
                                            false,
                                            !busy,
                                        )
                                        .on_hover_text("Publish an immutable document version")
                                        .clicked()
                                        {
                                            action = Some(EditorAction::Publish);
                                        }
                                    });
                                    group(ui, "Layout tables", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Table,
                                            "Part list",
                                            false,
                                            !busy,
                                        )
                                        .on_hover_text("Insert a Part List table on the sheet")
                                        .clicked()
                                        {
                                            self.drawing_workspace.table_source =
                                                DrawingTableSource::PartList;
                                            action = Some(EditorAction::PlaceTableTopRight);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Table,
                                            "Material BOM",
                                            false,
                                            !busy,
                                        )
                                        .on_hover_text("Insert a Material Summary (BOM) table on the sheet")
                                        .clicked()
                                        {
                                            self.drawing_workspace.table_source =
                                                DrawingTableSource::MaterialSummary;
                                            action = Some(EditorAction::PlaceTableTopRight);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Assembly,
                                            "Assemblies",
                                            false,
                                            !busy,
                                        )
                                        .on_hover_text("Insert an Assembly List table on the sheet")
                                        .clicked()
                                        {
                                            self.drawing_workspace.table_source =
                                                DrawingTableSource::AssemblyList;
                                            action = Some(EditorAction::PlaceTableTopRight);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Callout,
                                            "Place table",
                                            tool == DrawTool::InsertTable,
                                            !busy,
                                        )
                                        .on_hover_text("Choose a table or custom schedule in the right inspector and click to place")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::InsertTable);
                                        }
                                    });
                                    group(ui, "Output", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Sheet,
                                            "Export PDF",
                                            false,
                                            !busy,
                                        )
                                        .clicked()
                                        {
                                            action = Some(EditorAction::Export(Format::Pdf));
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Sheet,
                                            "Export SVG",
                                            false,
                                            !busy,
                                        )
                                        .clicked()
                                        {
                                            action = Some(EditorAction::Export(Format::Svg));
                                        }
                                    });
                                }
                                DrawingRibbonTab::Views => {
                                    group(ui, "Create", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Select,
                                            "Select",
                                            tool == DrawTool::Select,
                                            true,
                                        )
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::Select);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::NewView,
                                            "Add view",
                                            tool == DrawTool::AddView,
                                            !busy,
                                        )
                                        .on_hover_text("Place a Front, Top or Side orthographic view")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::AddView);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::CutPlane,
                                            "Section view",
                                            tool == DrawTool::AddSection,
                                            !busy,
                                        )
                                        .on_hover_text("Draw a cut line across a view and place a section view")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::AddSection);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Search,
                                            "Detail view",
                                            tool == DrawTool::AddDetail,
                                            !busy,
                                        )
                                        .on_hover_text("Draw a detail circle on a view and place a magnified detail")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::AddDetail);
                                        }
                                    });
                                    group(ui, "Display", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Numbering,
                                            "Auto marks",
                                            auto_marks,
                                            !busy,
                                        )
                                        .on_hover_text("Toggle automatic part position marks on all views")
                                        .clicked()
                                        {
                                            action = Some(EditorAction::ToggleAutoMarks(!auto_marks));
                                        }
                                        if drw_tool_button(ui, Icon::Fit, "Fit sheet", false, true)
                                            .clicked()
                                        {
                                            self.drawing_workspace.fit_next = true;
                                        }
                                    });
                                    group(ui, "Modify", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Delete,
                                            "Delete",
                                            false,
                                            has_sel && !busy,
                                        )
                                        .clicked()
                                        {
                                            action = Some(EditorAction::DeleteSelected);
                                        }
                                    });
                                }
                                DrawingRibbonTab::Annotate => {
                                    group(ui, "Dimensions", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Select,
                                            "Select",
                                            tool == DrawTool::Select,
                                            true,
                                        )
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::Select);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Move,
                                            "Horizontal",
                                            tool == DrawTool::DimHorizontal,
                                            !busy,
                                        )
                                        .on_hover_text("Horizontal model-scale dimension (snaps to steel vertices)")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::DimHorizontal);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Column,
                                            "Vertical",
                                            tool == DrawTool::DimVertical,
                                            !busy,
                                        )
                                        .on_hover_text("Vertical model-scale dimension (snaps to steel vertices)")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::DimVertical);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Brace,
                                            "Aligned",
                                            tool == DrawTool::DimAligned,
                                            !busy,
                                        )
                                        .on_hover_text("Aligned free model-scale dimension")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::DimAligned);
                                        }
                                    });
                                    group(ui, "Marks", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Callout,
                                            "Part mark",
                                            tool == DrawTool::AddMark,
                                            !busy,
                                        )
                                        .on_hover_text("Click a steel part in any view to place a leader mark")
                                        .clicked()
                                        {
                                            set_tool = Some(DrawTool::AddMark);
                                        }
                                        if drw_tool_button(
                                            ui,
                                            Icon::Numbering,
                                            "Auto marks",
                                            auto_marks,
                                            !busy,
                                        )
                                        .clicked()
                                        {
                                            action = Some(EditorAction::ToggleAutoMarks(!auto_marks));
                                        }
                                    });
                                    group(ui, "Drafting", &mut |ui| {
                                        for (t, icon, lbl) in [
                                            (DrawTool::DraftLine, Icon::Beam, "Line"),
                                            (DrawTool::DraftRect, Icon::Plate, "Rectangle"),
                                            (DrawTool::DraftCircle, Icon::Hole, "Circle"),
                                            (DrawTool::DraftText, Icon::Callout, "Text"),
                                        ] {
                                            if drw_tool_button(ui, icon, lbl, tool == t, !busy)
                                                .clicked()
                                            {
                                                set_tool = Some(t);
                                            }
                                        }
                                    });
                                    group(ui, "Modify", &mut |ui| {
                                        if drw_tool_button(
                                            ui,
                                            Icon::Delete,
                                            "Delete",
                                            false,
                                            has_sel && !busy,
                                        )
                                        .clicked()
                                        {
                                            action = Some(EditorAction::DeleteSelected);
                                        }
                                    });
                                }
                            }
                        });
                    });

                if let Some(next_tool) = set_tool {
                    self.drawing_workspace.tool = next_tool;
                    self.drawing_workspace.step = ToolStep::Idle;
                }
                ui.painter().line_segment(
                    [
                        pos2(ui.max_rect().left() - 10.0, bottom),
                        pos2(ui.max_rect().right() + 10.0, bottom),
                    ],
                    Stroke::new(1.0, palette.rule),
                );
            });

        if let Some(act) = action {
            self.handle_editor_action(act);
        }
    }

    /// Native right-side Inspector content while in `WorkspaceMode::Drawing`.
    pub(crate) fn drawing_inspector(&mut self, ui: &mut Ui) {
        let Some(canvas) = self.drawing_workspace.canvas.clone() else {
            return;
        };
        let busy = self.drawing_workspace.busy();
        let mut action: Option<EditorAction> = None;
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.set_max_width(ui.available_width());
        self.draw_inspector_ui(ui, &canvas, busy, &mut action);
        if let Some(act) = action {
            self.handle_editor_action(act);
        }
    }

    /// Full-screen 2D CAD Drawing Sheet rendered inside the central work area.
    pub(crate) fn drawing_central_panel(&mut self, ui: &mut Ui) {
        // Keyboard shortcuts: Esc cancels tool/selection, F fits sheet, Del deletes selected.
        let mut action: Option<EditorAction> = None;
        let wants_kb = ui.ctx().egui_wants_keyboard_input();
        if !wants_kb {
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                if self.drawing_workspace.tool != DrawTool::Select {
                    self.drawing_workspace.tool = DrawTool::Select;
                    self.drawing_workspace.step = ToolStep::Idle;
                } else {
                    self.drawing_workspace.selected = None;
                }
            }
            if ui.input(|i| i.key_pressed(egui::Key::F)) {
                self.drawing_workspace.fit_next = true;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace))
                && self.drawing_workspace.selected.is_some()
                && !self.drawing_workspace.busy()
            {
                action = Some(EditorAction::DeleteSelected);
            }
        }

        let Some(canvas) = self.drawing_workspace.canvas.clone() else {
            ui.centered_and_justified(|ui| {
                ui.label("Select a drawing from the Project Browser or create a new one.");
            });
            return;
        };
        let busy = self.drawing_workspace.busy();
        egui::Frame::new()
            .fill(Color32::from_rgb(0x24, 0x28, 0x2E))
            .show(ui, |ui| {
                self.draw_canvas_2d(ui, &canvas, busy, &mut action);
            });
        if let Some(act) = action {
            self.handle_editor_action(act);
        }
    }

    fn draw_inspector_ui(
        &mut self,
        ui: &mut Ui,
        canvas: &DrawingCanvas,
        busy: bool,
        action: &mut Option<EditorAction>,
    ) {
        let palette = Palette::current(ui);
        let ws = &mut self.drawing_workspace;

        // Contextual tool settings block.
        match ws.tool {
            DrawTool::AddView => {
                kit::type_box(ui, Icon::NewView, "Add view");
                kit::section(ui, "d-tool", "View settings", true, |ui| {
                    kit::prop_row(ui, "Plane", |ui| {
                        egui::ComboBox::from_id_salt("new-view-plane")
                            .width(ui.available_width())
                            .selected_text(ws.new_view_plane.as_str())
                            .show_ui(ui, |ui| {
                                for (p, title) in [
                                    ("front", "FRONT VIEW"),
                                    ("top", "TOP VIEW"),
                                    ("right", "SIDE VIEW"),
                                ] {
                                    if ui
                                        .selectable_value(&mut ws.new_view_plane, p.to_owned(), p)
                                        .clicked()
                                    {
                                        ws.new_view_title = title.to_owned();
                                    }
                                }
                            });
                    });
                    kit::prop_row(ui, "Scale", |ui| {
                        egui::ComboBox::from_id_salt("new-view-scale")
                            .width(ui.available_width())
                            .selected_text(format!("1:{}", ws.new_view_scale))
                            .show_ui(ui, |ui| {
                                for &s in SCALES {
                                    ui.selectable_value(
                                        &mut ws.new_view_scale,
                                        s,
                                        format!("1:{s}"),
                                    );
                                }
                            });
                    });
                    super::field(ui, "Title", &mut ws.new_view_title);
                });
                return;
            }
            DrawTool::AddSection => {
                kit::type_box(ui, Icon::CutPlane, "Section view");
                kit::section(ui, "d-sec", "Cut settings", true, |ui| {
                    super::field(ui, "Label", &mut ws.section_label);
                    kit::prop_row(ui, "Scale", |ui| {
                        egui::ComboBox::from_id_salt("sec-scale")
                            .width(ui.available_width())
                            .selected_text(format!("1:{}", ws.section_scale))
                            .show_ui(ui, |ui| {
                                for &s in SCALES {
                                    ui.selectable_value(&mut ws.section_scale, s, format!("1:{s}"));
                                }
                            });
                    });
                    kit::prop_row(ui, "Direction", |ui| {
                        ui.checkbox(&mut ws.section_flip, "Flip viewing side");
                    });
                });
                return;
            }
            DrawTool::AddDetail => {
                kit::type_box(ui, Icon::Search, "Detail view");
                kit::section(ui, "d-det", "Detail settings", true, |ui| {
                    super::field(ui, "Title", &mut ws.detail_label);
                    kit::prop_row(ui, "Scale", |ui| {
                        egui::ComboBox::from_id_salt("det-scale")
                            .width(ui.available_width())
                            .selected_text(format!("1:{}", ws.detail_scale))
                            .show_ui(ui, |ui| {
                                for &s in SCALES {
                                    ui.selectable_value(&mut ws.detail_scale, s, format!("1:{s}"));
                                }
                            });
                    });
                });
                return;
            }
            DrawTool::DimHorizontal | DrawTool::DimVertical | DrawTool::DimAligned => {
                kit::type_box(ui, Icon::Move, "Dimension");
                kit::section(ui, "d-dim", "Format", true, |ui| {
                    kit::prop_row(ui, "Decimals", |ui| {
                        ui.horizontal(|ui| {
                            for d in 0..=2u8 {
                                ui.selectable_value(&mut ws.dim_decimals, d, d.to_string());
                            }
                        });
                    });
                    super::field(ui, "Prefix", &mut ws.dim_prefix);
                });
                return;
            }
            DrawTool::AddMark => {
                kit::type_box(ui, Icon::Callout, "Part mark");
                kit::section(ui, "d-mrk", "Content & style", true, |ui| {
                    kit::prop_row(ui, "Content", |ui| {
                        egui::ComboBox::from_id_salt("mark-tpl")
                            .width(ui.available_width())
                            .selected_text(ws.mark_template.label())
                            .show_ui(ui, |ui| {
                                for tpl in [
                                    MarkTemplate::MarkAndProfile,
                                    MarkTemplate::MarkOnly,
                                    MarkTemplate::MarkProfileMaterial,
                                    MarkTemplate::Custom,
                                ] {
                                    ui.selectable_value(&mut ws.mark_template, tpl, tpl.label());
                                }
                            });
                    });
                    if ws.mark_template == MarkTemplate::Custom {
                        super::field(ui, "Text", &mut ws.mark_custom_text);
                    }
                    kit::prop_row(ui, "Frame", |ui| {
                        ui.horizontal(|ui| {
                            for frame in [MarkFrame::Underline, MarkFrame::Box, MarkFrame::None] {
                                ui.selectable_value(&mut ws.mark_frame, frame, frame.label());
                            }
                        });
                    });
                });
                return;
            }
            DrawTool::InsertTable => {
                kit::type_box(ui, Icon::Table, "Insert table");
                kit::section(ui, "d-tbl", "Table source", true, |ui| {
                    let cur_label = match &ws.table_source {
                        DrawingTableSource::PartList => "Part list".to_owned(),
                        DrawingTableSource::MaterialSummary => "Material summary (BOM)".to_owned(),
                        DrawingTableSource::AssemblyList => "Assembly list".to_owned(),
                        DrawingTableSource::Schedule { name } => name.clone(),
                        DrawingTableSource::Custom => "Custom / Notes table".to_owned(),
                    };
                    kit::prop_row(ui, "Table", |ui| {
                        egui::ComboBox::from_id_salt("ins-tbl-src")
                            .width(ui.available_width())
                            .selected_text(cur_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut ws.table_source,
                                    DrawingTableSource::PartList,
                                    "Part list",
                                );
                                ui.selectable_value(
                                    &mut ws.table_source,
                                    DrawingTableSource::MaterialSummary,
                                    "Material summary (BOM)",
                                );
                                ui.selectable_value(
                                    &mut ws.table_source,
                                    DrawingTableSource::AssemblyList,
                                    "Assembly list",
                                );
                                ui.selectable_value(
                                    &mut ws.table_source,
                                    DrawingTableSource::Custom,
                                    "Custom / Notes table",
                                );
                                for sched in &self.tables.catalog.schedules {
                                    ui.selectable_value(
                                        &mut ws.table_source,
                                        DrawingTableSource::Schedule {
                                            name: sched.name.clone(),
                                        },
                                        format!("Schedule: {}", sched.name),
                                    );
                                }
                            });
                    });
                    if ws.table_source != DrawingTableSource::Custom {
                        kit::prop_row(ui, "Scope", |ui| {
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut ws.table_scope,
                                    DrawingTableScope::DrawingElements,
                                    "Drawing",
                                );
                                ui.selectable_value(
                                    &mut ws.table_scope,
                                    DrawingTableScope::WholeModel,
                                    "Model",
                                );
                            });
                        });
                    }
                    ui.add_space(4.0);
                    if theme::button(ui, Kind::Primary, "Snap top-right", !busy).clicked() {
                        *action = Some(EditorAction::PlaceTableTopRight);
                    }
                });
                return;
            }
            DrawTool::DraftText => {
                kit::type_box(ui, Icon::Callout, "Drafting text");
                kit::section(ui, "d-txt", "Label", true, |ui| {
                    super::field(ui, "Text", &mut ws.draft_text);
                });
                return;
            }
            _ => {}
        }

        // Selected object inspector (Revit Properties Palette / Tekla Property Pane).
        match ws.selected.clone() {
            Some(SheetSelection::View(view_id)) => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let kind_label = match view.kind {
                        CanvasViewKind::Primary => "Primary view",
                        CanvasViewKind::Placed => "Projected view",
                        CanvasViewKind::Section => "Section view",
                        CanvasViewKind::Detail => "Detail view",
                    };
                    kit::type_box(ui, Icon::ViewFrame, kind_label);
                    kit::section(ui, "v-prop", "Properties", true, |ui| {
                        kit::prop_info(ui, "Title", view.title.as_deref(), "(untitled)");
                        if let Some(plane) = &view.plane {
                            kit::prop_info(ui, "Plane", Some(plane.as_str()), "—");
                        }
                        let scale_txt = format!("1:{}", view.scale_denominator);
                        kit::prop_info(ui, "Scale", Some(&scale_txt), "—");
                        let orig_txt = format!("{:.1}, {:.1} mm", view.origin[0], view.origin[1]);
                        kit::prop_info(ui, "Origin", Some(&orig_txt), "—");
                        if let Some(cut) = view.cut_mm {
                            let cut_txt = format!(
                                "{cut:.0} mm ({})",
                                view.cut_side.as_deref().unwrap_or("positive")
                            );
                            kit::prop_info(ui, "Cut plane", Some(&cut_txt), "—");
                        }
                    });
                    if view.kind != CanvasViewKind::Primary {
                        kit::section(ui, "v-scale", "Quick scale", true, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for &s in &[10.0, 15.0, 20.0, 25.0, 50.0, 100.0] {
                                    if ui
                                        .add_enabled(
                                            !busy,
                                            egui::Button::new(format!("1:{s}")).small(),
                                        )
                                        .clicked()
                                    {
                                        *action = Some(EditorAction::RescaleView(view_id, s));
                                    }
                                }
                            });
                        });
                        ui.add_space(6.0);
                        if theme::button(ui, Kind::Secondary, "Delete view", !busy).clicked() {
                            *action = Some(EditorAction::DeleteView(view_id));
                        }
                    }
                    return;
                }
            }
            Some(SheetSelection::Table(ref table_id)) => {
                if let Some(table) = canvas.extras.tables.iter().find(|t| t.id == *table_id) {
                    kit::type_box(ui, Icon::Table, "Drawing table");
                    kit::section(ui, "t-prop", "Properties", true, |ui| {
                        kit::prop_info(ui, "Title", Some(table.title.as_str()), "—");
                        let dims = format!(
                            "{:.0} × {:.0} mm ({} rows)",
                            table.total_width_mm(),
                            table.total_height_mm(),
                            table.rows.len()
                        );
                        kit::prop_info(ui, "Size", Some(&dims), "—");
                        kit::prop_row(ui, "Align", |ui| {
                            ui.horizontal(|ui| {
                                if ui.small_button("Top-right").clicked() {
                                    *action = Some(EditorAction::AlignTable(
                                        table_id.clone(),
                                        TableAnchor::TopRight,
                                    ));
                                }
                                if ui.small_button("Above title").clicked() {
                                    *action = Some(EditorAction::AlignTable(
                                        table_id.clone(),
                                        TableAnchor::AboveTitleBlock,
                                    ));
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if theme::button(ui, Kind::Primary, "Refresh", !busy).clicked() {
                            *action = Some(EditorAction::RefreshTables);
                        }
                        if theme::button(ui, Kind::Secondary, "Delete", !busy).clicked() {
                            *action = Some(EditorAction::DeleteTable(table_id.clone()));
                        }
                    });
                    if table.source == DrawingTableSource::Custom {
                        ui.add_space(4.0);
                        if theme::button(ui, Kind::Secondary, "+ Add note row", !busy).clicked() {
                            *action = Some(EditorAction::AddCustomTableRow(table_id.clone()));
                        }
                    }
                    return;
                }
            }
            Some(SheetSelection::Dimension(ref dim_id)) => {
                if let Some(dim) = canvas.extras.dimensions.iter().find(|d| d.id == *dim_id) {
                    kit::type_box(ui, Icon::Move, "Dimension");
                    kit::section(ui, "dim-prop", "Properties", true, |ui| {
                        kit::prop_info(ui, "Type", Some(dim.orientation.label()), "—");
                        let off = format!("{:.1} mm", dim.offset_mm);
                        kit::prop_info(ui, "Offset", Some(&off), "—");
                    });
                    ui.add_space(6.0);
                    if theme::button(ui, Kind::Secondary, "Delete dimension", !busy).clicked() {
                        *action = Some(EditorAction::DeleteDimension(dim_id.clone()));
                    }
                    return;
                }
            }
            Some(SheetSelection::Mark(ref mark_id)) => {
                if let Some(mark) = canvas.extras.marks.iter().find(|m| m.id == *mark_id) {
                    kit::type_box(ui, Icon::Callout, "Part mark");
                    kit::section(ui, "mrk-prop", "Properties", true, |ui| {
                        kit::prop_info(ui, "Text", Some(mark.text.as_str()), "—");
                        kit::prop_info(ui, "Frame", Some(mark.frame.label()), "—");
                    });
                    ui.add_space(6.0);
                    if theme::button(ui, Kind::Secondary, "Delete mark", !busy).clicked() {
                        *action = Some(EditorAction::DeleteMark(mark_id.clone()));
                    }
                    return;
                }
            }
            None => {}
        }

        // Default: Sheet & Drawing properties.
        let heading = format!("{} drawing", canvas.extras.kind.label());
        kit::type_box(ui, Icon::Sheet, &heading);
        kit::section(ui, "drw-info", "Document", true, |ui| {
            kit::prop_info(ui, "Name", Some(canvas.head.name.as_str()), "—");
            let sync = match canvas.head.freshness {
                Freshness::Current => "Up to date",
                Freshness::Stale => "Out of date",
                _ => canvas.head.freshness.as_str(),
            };
            kit::prop_info(ui, "Model sync", Some(sync), "—");
            let summary = format!(
                "{} view(s) · {} dim(s) · {} table(s)",
                canvas.views.len(),
                canvas.extras.dimensions.len() + usize::from(canvas.primary_dimension.is_some()),
                canvas.extras.tables.len()
            );
            kit::prop_info(ui, "Content", Some(&summary), "—");
            let mut auto_marks = canvas.extras.show_auto_marks;
            kit::prop_row(ui, "Auto marks", |ui| {
                if ui.checkbox(&mut auto_marks, "Show on views").changed() {
                    *action = Some(EditorAction::ToggleAutoMarks(auto_marks));
                }
            });
        });

        kit::section(ui, "drw-sheet", "Sheet & Title Block", true, |ui| {
            kit::prop_row(ui, "Size", |ui| {
                egui::ComboBox::from_id_salt("ed-sheet-size")
                    .width(ui.available_width())
                    .selected_text(ws.sheet_size.as_str().to_uppercase())
                    .show_ui(ui, |ui| {
                        for s in SIZES {
                            ui.selectable_value(&mut ws.sheet_size, s, s.as_str().to_uppercase());
                        }
                    });
            });
            super::field(ui, "Frame, mm", &mut ws.sheet_frame);
            super::field(ui, "Project", &mut ws.sheet_project);
            super::field(ui, "Author", &mut ws.sheet_author);
            kit::prop_row(ui, "", |ui| {
                if theme::button(ui, Kind::Primary, "Apply sheet", !busy).clicked() {
                    *action = Some(EditorAction::ApplySheet);
                }
            });
        });

        if !canvas.parts.is_empty() {
            kit::section(ui, "drw-parts", "Parts on drawing", false, |ui| {
                for p in canvas.parts.iter().take(32) {
                    let m = p.mark.as_deref().unwrap_or("—");
                    let info = format!("{} · {}", p.profile, p.name);
                    kit::prop_info(ui, m, Some(&info), "");
                }
                if canvas.parts.len() > 32 {
                    ui.label(
                        RichText::new(format!("and {} more…", canvas.parts.len() - 32))
                            .size(11.0)
                            .color(palette.muted),
                    );
                }
            });
        }

        kit::section(ui, "drw-exp", "Export folder", false, |ui| {
            super::field(ui, "Folder", &mut ws.export_dir);
            let vers = canvas.versions.len().to_string();
            kit::prop_info(ui, "Published", Some(&vers), "0");
        });
    }

    fn draw_canvas_2d(
        &mut self,
        ui: &mut Ui,
        canvas: &DrawingCanvas,
        busy: bool,
        action: &mut Option<EditorAction>,
    ) {
        let [sheet_w, sheet_h] = canvas
            .head
            .furniture
            .as_ref()
            .map_or([297.0, 420.0], |f| f.size.size_mm());
        let inset = canvas
            .head
            .furniture
            .as_ref()
            .map_or(DEFAULT_FRAME_INSET_MM, |f| f.frame_inset_mm);

        let avail = ui.available_size();
        let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let painter = ui.painter_at(rect);

        if self.drawing_workspace.fit_next && rect.width() > 20.0 && rect.height() > 20.0 {
            let zx = (rect.width() - 48.0) / sheet_w as f32;
            let zy = (rect.height() - 48.0) / sheet_h as f32;
            self.drawing_workspace.zoom_px_per_mm = zx.min(zy).clamp(0.4, 15.0);
            self.drawing_workspace.pan_paper_mm = [sheet_w * 0.5, sheet_h * 0.5];
            self.drawing_workspace.fit_next = false;
        }

        if response.hovered() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll.abs() > 0.01 {
                let factor = (1.0 + scroll * 0.002).clamp(0.7, 1.4);
                let old_zoom = self.drawing_workspace.zoom_px_per_mm;
                let new_zoom = (old_zoom * factor).clamp(0.3, 25.0);
                if let Some(pointer) = ui.input(|i| i.pointer.hover_pos()) {
                    let paper_before = screen_to_paper(
                        pointer,
                        rect.center(),
                        self.drawing_workspace.pan_paper_mm,
                        old_zoom,
                    );
                    self.drawing_workspace.zoom_px_per_mm = new_zoom;
                    let paper_after = screen_to_paper(
                        pointer,
                        rect.center(),
                        self.drawing_workspace.pan_paper_mm,
                        new_zoom,
                    );
                    self.drawing_workspace.pan_paper_mm[0] += paper_before[0] - paper_after[0];
                    self.drawing_workspace.pan_paper_mm[1] += paper_before[1] - paper_after[1];
                } else {
                    self.drawing_workspace.zoom_px_per_mm = new_zoom;
                }
            }
        }

        let zoom = self.drawing_workspace.zoom_px_per_mm;
        let pan = self.drawing_workspace.pan_paper_mm;
        let center = rect.center();
        let to_screen = |p: [f64; 2]| paper_to_screen(p, center, pan, zoom);
        let to_paper = |s: Pos2| screen_to_paper(s, center, pan, zoom);

        let pending_view_move = self.drawing_workspace.pending_view_move;
        let pending_dim_offset = self.drawing_workspace.pending_dim_offset.clone();
        let pending_mark_pos = self.drawing_workspace.pending_mark_pos.clone();
        let view_origin = move |v: &CanvasView| -> [f64; 2] {
            if let Some((id, orig)) = pending_view_move
                && id == v.id
            {
                orig
            } else {
                v.origin
            }
        };

        // 1. Paper shadow & sheet background.
        let paper_rect = Rect::from_min_max(to_screen([0.0, sheet_h]), to_screen([sheet_w, 0.0]));
        painter.rect_filled(
            paper_rect.translate(vec2(5.0, 5.0)),
            0.0,
            Color32::from_black_alpha(80),
        );
        painter.rect_filled(paper_rect, 0.0, Color32::from_rgb(0xFC, 0xFC, 0xFA));
        painter.rect_stroke(
            paper_rect,
            0.0,
            Stroke::new(1.0, Color32::from_gray(150)),
            StrokeKind::Inside,
        );

        // 2. Frame & title block.
        let frame_rect = Rect::from_min_max(
            to_screen([inset, sheet_h - inset]),
            to_screen([sheet_w - inset, inset]),
        );
        painter.rect_stroke(
            frame_rect,
            0.0,
            Stroke::new(1.2, Color32::BLACK),
            StrokeKind::Inside,
        );
        if let Some(furniture) = &canvas.head.furniture {
            let block_x = sheet_w - inset - TITLE_BLOCK_WIDTH_MM;
            let block_rect = Rect::from_min_max(
                to_screen([block_x, inset + TITLE_BLOCK_HEIGHT_MM]),
                to_screen([sheet_w - inset, inset]),
            );
            painter.rect_filled(block_rect, 0.0, Color32::WHITE);
            painter.rect_stroke(
                block_rect,
                0.0,
                Stroke::new(1.0, Color32::BLACK),
                StrokeKind::Inside,
            );
            let row_h = TITLE_BLOCK_HEIGHT_MM / 4.0;
            for r in 1..4 {
                let y = inset + r as f64 * row_h;
                painter.line_segment(
                    [to_screen([block_x, y]), to_screen([sheet_w - inset, y])],
                    Stroke::new(0.7, Color32::BLACK),
                );
            }
            painter.line_segment(
                [
                    to_screen([block_x + 30.0, inset]),
                    to_screen([block_x + 30.0, inset + TITLE_BLOCK_HEIGHT_MM]),
                ],
                Stroke::new(0.7, Color32::BLACK),
            );
            let font_px = (3.0 * zoom).clamp(6.0, 14.0);
            let rows = [
                (
                    "SCALE",
                    format!("1:{}", canvas.head.primary.scale_denominator),
                ),
                ("AUTHOR", furniture.author.clone()),
                ("DRAWING", canvas.head.name.clone()),
                ("PROJECT", furniture.project.clone()),
            ];
            for (idx, (label, val)) in rows.iter().enumerate() {
                let y_mid = inset + (idx as f64 + 0.5) * row_h;
                painter.text(
                    to_screen([block_x + 2.0, y_mid]),
                    egui::Align2::LEFT_CENTER,
                    *label,
                    FontId::proportional(font_px * 0.85),
                    Color32::from_gray(75),
                );
                painter.text(
                    to_screen([block_x + 32.0, y_mid]),
                    egui::Align2::LEFT_CENTER,
                    val,
                    FontId::proportional(font_px),
                    Color32::BLACK,
                );
            }
        }

        // 3. Draw every view (members + plates + section contours + details + titles).
        let mut snap_points: Vec<(DrawingViewId, [f64; 2])> = Vec::new();
        for view in &canvas.views {
            let orig = view_origin(view);
            let delta = [orig[0] - view.origin[0], orig[1] - view.origin[1]];
            let shift = |p: [f64; 2]| [p[0] + delta[0], p[1] + delta[1]];
            let is_selected =
                self.drawing_workspace.selected == Some(SheetSelection::View(view.id));

            if let Some([lx, ly, hx, hy]) = view.bounds_mm {
                let pad = 3.5;
                let vrect = Rect::from_min_max(
                    to_screen(shift([lx - pad, hy + pad])),
                    to_screen(shift([hx + pad, ly - pad])),
                );
                let border_color = if is_selected {
                    theme::BRAND
                } else {
                    Color32::from_rgba_unmultiplied(40, 110, 210, 55)
                };
                painter.rect_stroke(
                    vrect,
                    0.0,
                    Stroke::new(if is_selected { 1.6 } else { 0.8 }, border_color),
                    StrokeKind::Inside,
                );
            }

            let edge_stroke =
                Stroke::new((0.35 * zoom).clamp(1.0, 2.4), Color32::from_rgb(15, 23, 42));
            for edge in &view.edges {
                let a = shift(edge.paper_mm[0]);
                let b = shift(edge.paper_mm[1]);
                painter.line_segment([to_screen(a), to_screen(b)], edge_stroke);
                snap_points.push((view.id, a));
                snap_points.push((view.id, b));
            }

            let cut_stroke =
                Stroke::new((0.6 * zoom).clamp(1.6, 3.2), Color32::from_rgb(0, 60, 140));
            for contour in &view.cut_contours {
                let pts: Vec<Pos2> = contour.iter().map(|p| to_screen(shift(*p))).collect();
                if pts.len() >= 3 {
                    painter.add(egui::Shape::convex_polygon(
                        pts.clone(),
                        Color32::from_rgba_unmultiplied(59, 130, 246, 40),
                        Stroke::NONE,
                    ));
                    for i in 0..pts.len() {
                        if let (Some(&p0), Some(&p1)) = (pts.get(i), pts.get((i + 1) % pts.len())) {
                            painter.line_segment([p0, p1], cut_stroke);
                        }
                    }
                }
            }

            if let Some((dc, dr)) = view.detail_ring {
                painter.circle_stroke(
                    to_screen(shift(dc)),
                    (dr as f32) * zoom,
                    Stroke::new(1.0, Color32::from_rgb(30, 64, 175)),
                );
            }
            if view.kind == CanvasViewKind::Detail
                && let (Some(parent_id), Some(c), Some(r)) =
                    (view.parent_id, view.detail_center_mm, view.detail_radius_mm)
                && let Some(parent) = canvas.views.iter().find(|v| v.id == parent_id)
            {
                let p_orig = view_origin(parent);
                let pd = [p_orig[0] - parent.origin[0], p_orig[1] - parent.origin[1]];
                let pc = [c[0] + pd[0], c[1] + pd[1]];
                painter.circle_stroke(
                    to_screen(pc),
                    (r as f32) * zoom,
                    Stroke::new(1.1, Color32::from_rgb(180, 83, 9)),
                );
                if let Some(title) = &view.title {
                    painter.text(
                        to_screen([pc[0] + r * 0.75 + 1.5, pc[1] + r * 0.75 + 1.5]),
                        egui::Align2::LEFT_BOTTOM,
                        title,
                        FontId::proportional((3.2 * zoom).clamp(8.0, 14.0)),
                        Color32::from_rgb(180, 83, 9),
                    );
                }
            }

            if canvas.extras.show_auto_marks {
                let mut seen_el = std::collections::BTreeSet::new();
                for part in &canvas.parts {
                    let Some(mark) = &part.mark else { continue };
                    if !seen_el.insert(part.id) {
                        continue;
                    }
                    let mut lo = [f64::INFINITY; 2];
                    let mut hi = [f64::NEG_INFINITY; 2];
                    for edge in &view.edges {
                        if edge.element_id == part.id {
                            for p in edge.paper_mm {
                                let sp = shift(p);
                                lo[0] = lo[0].min(sp[0]);
                                lo[1] = lo[1].min(sp[1]);
                                hi[0] = hi[0].max(sp[0]);
                                hi[1] = hi[1].max(sp[1]);
                            }
                        }
                    }
                    if lo[0].is_finite() {
                        painter.text(
                            to_screen([lo[0], hi[1] + 2.0]),
                            egui::Align2::LEFT_BOTTOM,
                            mark,
                            FontId::proportional((3.2 * zoom).clamp(8.0, 14.0)),
                            Color32::from_rgb(15, 118, 110),
                        );
                    }
                }
            }

            let title_pos = match view.bounds_mm {
                Some([lx, ly, hx, _]) => shift([0.5 * (lx + hx), ly - 6.0]),
                None => orig,
            };
            let title_text = match &view.title {
                Some(t) => format!("{t}  1:{}", view.scale_denominator),
                None => format!("1:{}", view.scale_denominator),
            };
            painter.text(
                to_screen(title_pos),
                egui::Align2::CENTER_TOP,
                title_text,
                FontId::proportional((3.4 * zoom).clamp(8.0, 15.0)),
                Color32::BLACK,
            );
        }

        // 4. Primary associative dimension.
        if let Some(dim) = &canvas.primary_dimension {
            let dim_stroke = Stroke::new(1.0, Color32::from_rgb(0, 100, 160));
            painter.line_segment(
                [
                    to_screen(dim.anchors_paper_mm[0]),
                    to_screen(dim.line_paper_mm[0]),
                ],
                dim_stroke,
            );
            painter.line_segment(
                [
                    to_screen(dim.anchors_paper_mm[1]),
                    to_screen(dim.line_paper_mm[1]),
                ],
                dim_stroke,
            );
            painter.line_segment(
                [
                    to_screen(dim.line_paper_mm[0]),
                    to_screen(dim.line_paper_mm[1]),
                ],
                dim_stroke,
            );
            let mid = [
                0.5 * (dim.line_paper_mm[0][0] + dim.line_paper_mm[1][0]),
                0.5 * (dim.line_paper_mm[0][1] + dim.line_paper_mm[1][1]),
            ];
            painter.text(
                to_screen([mid[0], mid[1] + 1.5]),
                egui::Align2::CENTER_BOTTOM,
                &dim.label_mm,
                FontId::proportional((3.0 * zoom).clamp(8.0, 14.0)),
                Color32::from_rgb(0, 90, 150),
            );
        }

        // 5. Section callout traces on parent views.
        for callout in &canvas.extras.section_callouts {
            let Some(parent) = canvas.views.iter().find(|v| v.id == callout.parent_view_id) else {
                continue;
            };
            let orig = view_origin(parent);
            let a = [orig[0] + callout.a_rel_mm[0], orig[1] + callout.a_rel_mm[1]];
            let b = [orig[0] + callout.b_rel_mm[0], orig[1] + callout.b_rel_mm[1]];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = dx.hypot(dy);
            if len > 0.5 {
                let ux = dx / len;
                let uy = dy / len;
                let sign = if callout.arrow_side >= 0.0 { 1.0 } else { -1.0 };
                let nx = -uy * sign;
                let ny = ux * sign;
                let stroke = Stroke::new(1.5, Color32::from_rgb(185, 28, 28));
                painter.line_segment([to_screen(a), to_screen(b)], stroke);
                for pt in [a, b] {
                    let tip = [pt[0] + nx * 6.0, pt[1] + ny * 6.0];
                    painter.line_segment([to_screen(pt), to_screen(tip)], stroke);
                    painter.text(
                        to_screen([tip[0] + nx * 2.5, tip[1] + ny * 2.5]),
                        egui::Align2::CENTER_CENTER,
                        &callout.label,
                        FontId::proportional((3.6 * zoom).clamp(9.0, 16.0)),
                        Color32::from_rgb(185, 28, 28),
                    );
                }
            }
        }

        // 6. User-placed model-scale dimensions (with live drag offset preview!).
        for dim in &canvas.extras.dimensions {
            let Some(view) = canvas.views.iter().find(|v| v.id == dim.view_id) else {
                continue;
            };
            let orig = view_origin(view);
            let a = [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]];
            let b = [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]];
            let offset = if let Some((id, off)) = &pending_dim_offset
                && id == &dim.id
            {
                *off
            } else {
                dim.offset_mm
            };
            let Some((la, lb, model_mm)) =
                dimension_geometry(a, b, dim.orientation, offset, view.scale_denominator)
            else {
                continue;
            };
            let is_sel =
                self.drawing_workspace.selected == Some(SheetSelection::Dimension(dim.id.clone()));
            let color = if is_sel {
                theme::BRAND
            } else {
                Color32::from_rgb(3, 105, 161)
            };
            let stroke = Stroke::new(if is_sel { 1.7 } else { 1.0 }, color);
            painter.line_segment([to_screen(a), to_screen(la)], stroke);
            painter.line_segment([to_screen(b), to_screen(lb)], stroke);
            painter.line_segment([to_screen(la), to_screen(lb)], stroke);
            painter.circle_filled(to_screen(la), 2.2, color);
            painter.circle_filled(to_screen(lb), 2.2, color);
            let label = format!(
                "{}{:.*}{}",
                dim.prefix,
                usize::from(dim.decimal_places.min(3)),
                model_mm,
                dim.suffix
            );
            let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
            painter.text(
                to_screen([mid[0], mid[1] + 1.4]),
                egui::Align2::CENTER_BOTTOM,
                label,
                FontId::proportional((2.9 * zoom).clamp(8.0, 14.0)),
                color,
            );
        }

        // 7. User-placed Part Marks with Leaders (with live drag preview!).
        for mark in &canvas.extras.marks {
            let Some(view) = canvas.views.iter().find(|v| v.id == mark.view_id) else {
                continue;
            };
            let orig = view_origin(view);
            let anchor = [
                orig[0] + mark.anchor_rel_mm[0],
                orig[1] + mark.anchor_rel_mm[1],
            ];
            let rel = if let Some((id, p)) = &pending_mark_pos
                && id == &mark.id
            {
                *p
            } else {
                mark.text_rel_mm
            };
            let pos = [orig[0] + rel[0], orig[1] + rel[1]];
            let is_sel =
                self.drawing_workspace.selected == Some(SheetSelection::Mark(mark.id.clone()));
            let color = if is_sel {
                theme::BRAND
            } else {
                Color32::from_rgb(15, 118, 110)
            };
            let stroke = Stroke::new(if is_sel { 1.7 } else { 1.1 }, color);
            let est_w = (mark.text.chars().count().max(1) as f64 * mark.text_height_mm * 0.72
                + 2.5)
                .max(10.0);
            let dir = if pos[0] >= anchor[0] { 1.0 } else { -1.0 };
            let shelf_end = [pos[0] + dir * est_w, pos[1]];
            painter.line_segment([to_screen(anchor), to_screen(pos)], stroke);
            painter.circle_filled(to_screen(anchor), 2.5, color);
            match mark.frame {
                MarkFrame::Underline => {
                    painter.line_segment([to_screen(pos), to_screen(shelf_end)], stroke);
                }
                MarkFrame::Box => {
                    let x0 = pos[0].min(shelf_end[0]);
                    let x1 = pos[0].max(shelf_end[0]);
                    let y0 = pos[1];
                    let y1 = pos[1] + mark.text_height_mm + 2.2;
                    let box_r = Rect::from_min_max(to_screen([x0, y1]), to_screen([x1, y0]));
                    painter.rect_filled(box_r, 0.0, Color32::WHITE);
                    painter.rect_stroke(box_r, 0.0, stroke, StrokeKind::Inside);
                }
                MarkFrame::None => {}
            }
            let tx = pos[0].min(shelf_end[0]) + 1.2;
            painter.text(
                to_screen([tx, pos[1] + 1.0]),
                egui::Align2::LEFT_BOTTOM,
                &mark.text,
                FontId::proportional((mark.text_height_mm as f32 * zoom).clamp(8.0, 15.0)),
                color,
            );
        }

        // 8. Inserted Tables on sheet.
        for table in &canvas.extras.tables {
            let orig = if let Some((id, p)) = &self.drawing_workspace.pending_table_move
                && id == &table.id
            {
                *p
            } else {
                table.origin_mm
            };
            let is_sel =
                self.drawing_workspace.selected == Some(SheetSelection::Table(table.id.clone()));
            paint_table_2d(&painter, table, orig, &to_screen, zoom, is_sel);
        }

        // 9. Document drafting entities.
        for entity in &canvas.drafting {
            let visible = canvas
                .layers
                .iter()
                .find(|l| l.id == entity.layer)
                .is_none_or(|l| l.visible);
            if !visible {
                continue;
            }
            let stroke = Stroke::new(1.0, Color32::from_rgb(55, 65, 81));
            let c = &entity.coordinates;
            match entity.kind.as_str() {
                "line" => {
                    if let [ax, ay, bx, by] = c.as_slice() {
                        painter
                            .line_segment([to_screen([*ax, *ay]), to_screen([*bx, *by])], stroke);
                    }
                }
                "rectangle" => {
                    if let [ax, ay, bx, by] = c.as_slice() {
                        let r = Rect::from_two_pos(to_screen([*ax, *ay]), to_screen([*bx, *by]));
                        painter.rect_stroke(r, 0.0, stroke, StrokeKind::Inside);
                    }
                }
                "circle" => {
                    if let [cx, cy, r] = c.as_slice() {
                        painter.circle_stroke(to_screen([*cx, *cy]), (*r as f32) * zoom, stroke);
                    }
                }
                "text" => {
                    if let ([ax, ay, h, ..], Some(txt)) = (c.as_slice(), &entity.payload) {
                        painter.text(
                            to_screen([*ax, *ay]),
                            egui::Align2::LEFT_BOTTOM,
                            txt,
                            FontId::proportional((*h as f32 * zoom).clamp(7.0, 18.0)),
                            Color32::BLACK,
                        );
                    }
                }
                _ => {}
            }
        }

        // 10. Pointer hover snap & live rubber-band preview.
        let hover_screen = response.hover_pos();
        let snapped_hover = hover_screen.map(|pos| {
            let raw = to_paper(pos);
            let use_snap = matches!(
                self.drawing_workspace.tool,
                DrawTool::DimHorizontal
                    | DrawTool::DimVertical
                    | DrawTool::DimAligned
                    | DrawTool::AddSection
                    | DrawTool::AddMark
                    | DrawTool::AddDetail
            );
            if use_snap
                && let Some((vid, sp)) = nearest_snap(raw, &snap_points, 12.0 / f64::from(zoom))
            {
                let s = to_screen(sp);
                painter.rect_stroke(
                    Rect::from_center_size(s, vec2(8.0, 8.0)),
                    0.0,
                    Stroke::new(1.5, Color32::from_rgb(22, 163, 74)),
                    StrokeKind::Inside,
                );
                (Some(vid), sp)
            } else {
                (find_view_at(canvas, raw, &view_origin), raw)
            }
        });

        if let Some((_, cur_paper)) = snapped_hover {
            let preview_stroke = Stroke::new(1.3, theme::BRAND);
            match (&self.drawing_workspace.tool, &self.drawing_workspace.step) {
                (DrawTool::AddSection, ToolStep::Point1 { paper_mm, .. }) => {
                    painter
                        .line_segment([to_screen(*paper_mm), to_screen(cur_paper)], preview_stroke);
                }
                (DrawTool::AddDetail, ToolStep::Point1 { paper_mm, .. }) => {
                    let r = (cur_paper[0] - paper_mm[0]).hypot(cur_paper[1] - paper_mm[1]);
                    painter.circle_stroke(to_screen(*paper_mm), (r as f32) * zoom, preview_stroke);
                }
                (
                    DrawTool::DimHorizontal | DrawTool::DimVertical | DrawTool::DimAligned,
                    ToolStep::Point1 { paper_mm, .. },
                ) => {
                    painter
                        .line_segment([to_screen(*paper_mm), to_screen(cur_paper)], preview_stroke);
                }
                (
                    DrawTool::DimHorizontal | DrawTool::DimVertical | DrawTool::DimAligned,
                    ToolStep::DimOffset {
                        a_paper_mm,
                        b_paper_mm,
                        ..
                    },
                ) => {
                    let orient = dim_orientation_for(self.drawing_workspace.tool);
                    let offset = compute_dim_offset(*a_paper_mm, *b_paper_mm, cur_paper, orient);
                    if let Some((la, lb, _)) =
                        dimension_geometry(*a_paper_mm, *b_paper_mm, orient, offset, 1.0)
                    {
                        painter
                            .line_segment([to_screen(*a_paper_mm), to_screen(la)], preview_stroke);
                        painter
                            .line_segment([to_screen(*b_paper_mm), to_screen(lb)], preview_stroke);
                        painter.line_segment([to_screen(la), to_screen(lb)], preview_stroke);
                    }
                }
                (
                    DrawTool::AddMark,
                    ToolStep::MarkPlace {
                        anchor_paper_mm,
                        suggested_text,
                        ..
                    },
                ) => {
                    painter.line_segment(
                        [to_screen(*anchor_paper_mm), to_screen(cur_paper)],
                        preview_stroke,
                    );
                    painter.text(
                        to_screen([cur_paper[0] + 2.0, cur_paper[1] + 1.0]),
                        egui::Align2::LEFT_BOTTOM,
                        suggested_text,
                        FontId::proportional((3.0 * zoom).clamp(8.0, 14.0)),
                        theme::BRAND,
                    );
                }
                (DrawTool::DraftLine, ToolStep::Point1 { paper_mm, .. }) => {
                    painter
                        .line_segment([to_screen(*paper_mm), to_screen(cur_paper)], preview_stroke);
                }
                (DrawTool::DraftRect, ToolStep::Point1 { paper_mm, .. }) => {
                    let r = Rect::from_two_pos(to_screen(*paper_mm), to_screen(cur_paper));
                    painter.rect_stroke(r, 0.0, preview_stroke, StrokeKind::Inside);
                }
                (DrawTool::DraftCircle, ToolStep::Point1 { paper_mm, .. }) => {
                    let r = (cur_paper[0] - paper_mm[0]).hypot(cur_paper[1] - paper_mm[1]);
                    painter.circle_stroke(to_screen(*paper_mm), (r as f32) * zoom, preview_stroke);
                }
                _ => {}
            }
        }

        // 11. Direct manipulation drag: Pan, Table, Dimension offset, Mark label, or View!
        let pan_button = ui.input(|i| i.pointer.middle_down() || i.pointer.secondary_down());
        if response.drag_started() {
            if let Some(pointer) = response.interact_pointer_pos() {
                if pan_button {
                    self.drawing_workspace.drag = Some(CanvasDrag::Pan {
                        last_screen: pointer,
                    });
                } else if self.drawing_workspace.tool == DrawTool::Select && !busy {
                    let p = to_paper(pointer);
                    if let Some(tbl) = hit_test_table(canvas, p) {
                        self.drawing_workspace.selected =
                            Some(SheetSelection::Table(tbl.id.clone()));
                        self.drawing_workspace.drag = Some(CanvasDrag::MoveTable {
                            id: tbl.id.clone(),
                            grab_paper: p,
                            start_origin: tbl.origin_mm,
                        });
                    } else if let Some(dim) = hit_test_dimension_ref(canvas, p, &view_origin)
                        && let Some(view) = canvas.views.iter().find(|v| v.id == dim.view_id)
                    {
                        let orig = view_origin(view);
                        self.drawing_workspace.selected =
                            Some(SheetSelection::Dimension(dim.id.clone()));
                        self.drawing_workspace.drag = Some(CanvasDrag::MoveDim {
                            id: dim.id.clone(),
                            a_paper: [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]],
                            b_paper: [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]],
                            orientation: dim.orientation,
                        });
                    } else if let Some(mark) = hit_test_mark_ref(canvas, p, &view_origin) {
                        self.drawing_workspace.selected =
                            Some(SheetSelection::Mark(mark.id.clone()));
                        self.drawing_workspace.drag = Some(CanvasDrag::MoveMark {
                            id: mark.id.clone(),
                            grab_paper: p,
                            start_rel: mark.text_rel_mm,
                        });
                    } else if let Some(v) = hit_test_view(canvas, p, &view_origin) {
                        self.drawing_workspace.selected = Some(SheetSelection::View(v.id));
                        if v.kind != CanvasViewKind::Primary {
                            self.drawing_workspace.drag = Some(CanvasDrag::MoveView {
                                id: v.id,
                                grab_paper: p,
                                start_origin: v.origin,
                            });
                        }
                    }
                }
            }
        } else if response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            match &mut self.drawing_workspace.drag {
                Some(CanvasDrag::Pan { last_screen }) => {
                    let delta = pointer - *last_screen;
                    *last_screen = pointer;
                    self.drawing_workspace.pan_paper_mm[0] -= f64::from(delta.x / zoom);
                    self.drawing_workspace.pan_paper_mm[1] += f64::from(delta.y / zoom);
                }
                Some(CanvasDrag::MoveView {
                    id,
                    grab_paper,
                    start_origin,
                }) => {
                    let cur = to_paper(pointer);
                    let mut next = [
                        ((start_origin[0] + cur[0] - grab_paper[0]) * 10.0).round() / 10.0,
                        ((start_origin[1] + cur[1] - grab_paper[1]) * 10.0).round() / 10.0,
                    ];
                    for other in &canvas.views {
                        if other.id == *id {
                            continue;
                        }
                        if (next[0] - other.origin[0]).abs() <= ALIGN_TOL_MM {
                            next[0] = other.origin[0];
                            painter.line_segment(
                                [
                                    to_screen([other.origin[0], 0.0]),
                                    to_screen([other.origin[0], sheet_h]),
                                ],
                                Stroke::new(0.8, Color32::from_rgb(59, 130, 246)),
                            );
                        }
                        if (next[1] - other.origin[1]).abs() <= ALIGN_TOL_MM {
                            next[1] = other.origin[1];
                            painter.line_segment(
                                [
                                    to_screen([0.0, other.origin[1]]),
                                    to_screen([sheet_w, other.origin[1]]),
                                ],
                                Stroke::new(0.8, Color32::from_rgb(59, 130, 246)),
                            );
                        }
                    }
                    self.drawing_workspace.pending_view_move = Some((*id, next));
                }
                Some(CanvasDrag::MoveTable {
                    id,
                    grab_paper,
                    start_origin,
                }) => {
                    let cur = to_paper(pointer);
                    let next = [
                        (((start_origin[0] + cur[0] - grab_paper[0]) * 10.0).round() / 10.0)
                            .clamp(inset, sheet_w - inset - 15.0),
                        (((start_origin[1] + cur[1] - grab_paper[1]) * 10.0).round() / 10.0)
                            .clamp(inset + 15.0, sheet_h - inset),
                    ];
                    self.drawing_workspace.pending_table_move = Some((id.clone(), next));
                }
                Some(CanvasDrag::MoveDim {
                    id,
                    a_paper,
                    b_paper,
                    orientation,
                    ..
                }) => {
                    let cur = to_paper(pointer);
                    let off = (compute_dim_offset(*a_paper, *b_paper, cur, *orientation) * 10.0)
                        .round()
                        / 10.0;
                    self.drawing_workspace.pending_dim_offset = Some((id.clone(), off));
                }
                Some(CanvasDrag::MoveMark {
                    id,
                    grab_paper,
                    start_rel,
                    ..
                }) => {
                    let cur = to_paper(pointer);
                    let next = [
                        ((start_rel[0] + cur[0] - grab_paper[0]) * 10.0).round() / 10.0,
                        ((start_rel[1] + cur[1] - grab_paper[1]) * 10.0).round() / 10.0,
                    ];
                    self.drawing_workspace.pending_mark_pos = Some((id.clone(), next));
                }
                None => {}
            }
        }
        if response.drag_stopped() {
            let drag = self.drawing_workspace.drag.take();
            match drag {
                Some(CanvasDrag::MoveView { id, .. }) => {
                    if let Some((_, orig)) = self.drawing_workspace.pending_view_move.take() {
                        *action = Some(EditorAction::MoveView(id, orig));
                    }
                }
                Some(CanvasDrag::MoveTable { id, .. }) => {
                    if let Some((_, orig)) = self.drawing_workspace.pending_table_move.take() {
                        *action = Some(EditorAction::MoveTable(id, orig));
                    }
                }
                Some(CanvasDrag::MoveDim { id, .. }) => {
                    if let Some((_, off)) = self.drawing_workspace.pending_dim_offset.take() {
                        *action = Some(EditorAction::MoveDimension(id, off));
                    }
                }
                Some(CanvasDrag::MoveMark { id, .. }) => {
                    if let Some((_, rel)) = self.drawing_workspace.pending_mark_pos.take() {
                        *action = Some(EditorAction::MoveMark(id, rel));
                    }
                }
                _ => {}
            }
        }

        // 12. Click handling.
        if response.clicked()
            && !busy
            && let Some(click_screen) = response.interact_pointer_pos()
        {
            let (hit_view, click_paper) = snapped_hover.unwrap_or_else(|| {
                let p = to_paper(click_screen);
                (find_view_at(canvas, p, &view_origin), p)
            });
            self.handle_canvas_click(canvas, hit_view, click_paper, &view_origin, action);
        }
    }

    fn handle_canvas_click(
        &mut self,
        canvas: &DrawingCanvas,
        hit_view: Option<DrawingViewId>,
        click_paper: [f64; 2],
        view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
        action: &mut Option<EditorAction>,
    ) {
        let ws = &mut self.drawing_workspace;
        match ws.tool {
            DrawTool::Select => {
                if let Some(tbl) = hit_test_table(canvas, click_paper) {
                    ws.selected = Some(SheetSelection::Table(tbl.id.clone()));
                } else if let Some(dim) = hit_test_dimension_ref(canvas, click_paper, view_origin) {
                    ws.selected = Some(SheetSelection::Dimension(dim.id.clone()));
                } else if let Some(mark) = hit_test_mark_ref(canvas, click_paper, view_origin) {
                    ws.selected = Some(SheetSelection::Mark(mark.id.clone()));
                } else if let Some(v) = hit_test_view(canvas, click_paper, view_origin) {
                    ws.selected = Some(SheetSelection::View(v.id));
                } else {
                    ws.selected = None;
                }
            }
            DrawTool::AddView => {
                *action = Some(EditorAction::AddView {
                    plane: ws.new_view_plane.clone(),
                    scale: ws.new_view_scale,
                    origin: [
                        (click_paper[0] * 10.0).round() / 10.0,
                        (click_paper[1] * 10.0).round() / 10.0,
                    ],
                    title: ws.new_view_title.clone(),
                });
                ws.tool = DrawTool::Select;
            }
            DrawTool::AddSection => match ws.step.clone() {
                ToolStep::Idle => {
                    if let Some(vid) = hit_view {
                        ws.step = ToolStep::Point1 {
                            view_id: Some(vid),
                            paper_mm: click_paper,
                        };
                    } else {
                        ws.note = Some(Err(
                            "Click inside a view to start the section cut line.".into()
                        ));
                    }
                }
                ToolStep::Point1 {
                    view_id: Some(parent_id),
                    paper_mm: a,
                } => {
                    let Some(parent) = canvas.views.iter().find(|v| v.id == parent_id) else {
                        ws.step = ToolStep::Idle;
                        return;
                    };
                    let dx = click_paper[0] - a[0];
                    let dy = click_paper[1] - a[1];
                    if dx.hypot(dy) < 2.0 {
                        ws.note =
                            Some(Err("Pick a second point further along the cut line.".into()));
                        return;
                    }
                    let mid = [0.5 * (a[0] + click_paper[0]), 0.5 * (a[1] + click_paper[1])];
                    let parent_plane = parent.plane.as_deref().unwrap_or("front");
                    let vertical_cut = dy.abs() >= dx.abs();
                    let (sec_plane, cut_mm) = match (parent_plane, vertical_cut) {
                        ("front", true) => (
                            "right",
                            (mid[0] - parent.origin[0]) * parent.scale_denominator,
                        ),
                        ("front", false) => (
                            "top",
                            (mid[1] - parent.origin[1]) * parent.scale_denominator,
                        ),
                        ("top", true) => (
                            "right",
                            (mid[0] - parent.origin[0]) * parent.scale_denominator,
                        ),
                        ("top", false) => (
                            "front",
                            (mid[1] - parent.origin[1]) * parent.scale_denominator,
                        ),
                        (_, true) => (
                            "front",
                            (mid[0] - parent.origin[0]) * parent.scale_denominator,
                        ),
                        (_, false) => (
                            "top",
                            (mid[1] - parent.origin[1]) * parent.scale_denominator,
                        ),
                    };
                    let side = if ws.section_flip {
                        "negative"
                    } else {
                        "positive"
                    };
                    let arrow_side = if ws.section_flip { -1.0 } else { 1.0 };
                    ws.step = ToolStep::SectionPlace {
                        parent_view_id: parent_id,
                        a_paper_mm: a,
                        b_paper_mm: click_paper,
                        plane: sec_plane.to_owned(),
                        cut_mm: cut_mm.round(),
                        side: side.to_owned(),
                        arrow_side,
                    };
                }
                ToolStep::SectionPlace {
                    parent_view_id,
                    a_paper_mm,
                    b_paper_mm,
                    plane,
                    cut_mm,
                    side,
                    arrow_side,
                } => {
                    *action = Some(EditorAction::AddSection {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        plane,
                        cut_mm,
                        side,
                        arrow_side,
                        origin: [
                            (click_paper[0] * 10.0).round() / 10.0,
                            (click_paper[1] * 10.0).round() / 10.0,
                        ],
                    });
                    ws.step = ToolStep::Idle;
                    ws.tool = DrawTool::Select;
                }
                _ => ws.step = ToolStep::Idle,
            },
            DrawTool::AddDetail => match ws.step.clone() {
                ToolStep::Idle => {
                    if let Some(vid) = hit_view
                        && canvas.views.iter().find(|v| v.id == vid).is_some_and(|v| {
                            matches!(v.kind, CanvasViewKind::Primary | CanvasViewKind::Placed)
                        })
                    {
                        ws.step = ToolStep::Point1 {
                            view_id: Some(vid),
                            paper_mm: click_paper,
                        };
                    } else {
                        ws.note = Some(Err(
                            "Click inside a primary or placed view for the detail centre.".into(),
                        ));
                    }
                }
                ToolStep::Point1 {
                    view_id: Some(parent_id),
                    paper_mm: center,
                } => {
                    let radius = (click_paper[0] - center[0]).hypot(click_paper[1] - center[1]);
                    if radius < 2.0 {
                        ws.note = Some(Err("Pick a detail radius of at least 2 mm.".into()));
                        return;
                    }
                    ws.step = ToolStep::DetailPlace {
                        parent_view_id: parent_id,
                        center_paper_mm: center,
                        radius_mm: (radius * 10.0).round() / 10.0,
                    };
                }
                ToolStep::DetailPlace {
                    parent_view_id,
                    center_paper_mm,
                    radius_mm,
                } => {
                    *action = Some(EditorAction::AddDetail {
                        parent_view_id,
                        center_paper_mm,
                        radius_mm,
                        origin: [
                            (click_paper[0] * 10.0).round() / 10.0,
                            (click_paper[1] * 10.0).round() / 10.0,
                        ],
                    });
                    ws.step = ToolStep::Idle;
                    ws.tool = DrawTool::Select;
                }
                _ => ws.step = ToolStep::Idle,
            },
            DrawTool::DimHorizontal | DrawTool::DimVertical | DrawTool::DimAligned => {
                match ws.step.clone() {
                    ToolStep::Idle => {
                        if let Some(vid) = hit_view {
                            ws.step = ToolStep::Point1 {
                                view_id: Some(vid),
                                paper_mm: click_paper,
                            };
                        } else {
                            ws.note = Some(Err("Click a vertex inside a drawing view.".into()));
                        }
                    }
                    ToolStep::Point1 {
                        view_id: Some(vid),
                        paper_mm: a,
                    } => {
                        if (click_paper[0] - a[0]).hypot(click_paper[1] - a[1]) < 0.2 {
                            ws.note = Some(Err("Pick a distinct second point.".into()));
                            return;
                        }
                        ws.step = ToolStep::DimOffset {
                            view_id: vid,
                            a_paper_mm: a,
                            b_paper_mm: click_paper,
                        };
                    }
                    ToolStep::DimOffset {
                        view_id,
                        a_paper_mm,
                        b_paper_mm,
                    } => {
                        let orient = dim_orientation_for(ws.tool);
                        let offset =
                            compute_dim_offset(a_paper_mm, b_paper_mm, click_paper, orient);
                        *action = Some(EditorAction::AddDimension {
                            view_id,
                            a_paper_mm,
                            b_paper_mm,
                            orientation: orient,
                            offset_mm: (offset * 10.0).round() / 10.0,
                        });
                        ws.step = ToolStep::Idle;
                    }
                    _ => ws.step = ToolStep::Idle,
                }
            }
            DrawTool::AddMark => match ws.step.clone() {
                ToolStep::Idle => {
                    if let Some(vid) = hit_view
                        && let Some(view) = canvas.views.iter().find(|v| v.id == vid)
                    {
                        let hit_el = nearest_element_in_view(view, click_paper);
                        let part = hit_el
                            .and_then(|id| canvas.parts.iter().find(|p| p.id == id))
                            .or_else(|| canvas.parts.first());
                        let suggested = ws.mark_template.format_part(part, &ws.mark_custom_text);
                        ws.step = ToolStep::MarkPlace {
                            view_id: vid,
                            element_id: part.map(|p| p.id),
                            anchor_paper_mm: click_paper,
                            suggested_text: suggested,
                        };
                    } else {
                        ws.note = Some(Err("Click a steel part inside a view.".into()));
                    }
                }
                ToolStep::MarkPlace {
                    view_id,
                    element_id,
                    anchor_paper_mm,
                    suggested_text,
                } => {
                    *action = Some(EditorAction::AddMark {
                        view_id,
                        element_id,
                        anchor_paper_mm,
                        text_paper_mm: click_paper,
                        text: suggested_text,
                    });
                    ws.step = ToolStep::Idle;
                }
                _ => ws.step = ToolStep::Idle,
            },
            DrawTool::InsertTable => {
                *action = Some(EditorAction::PlaceTableAt(click_paper));
                ws.tool = DrawTool::Select;
            }
            DrawTool::DraftLine | DrawTool::DraftRect | DrawTool::DraftCircle => {
                match ws.step.clone() {
                    ToolStep::Idle => {
                        ws.step = ToolStep::Point1 {
                            view_id: None,
                            paper_mm: click_paper,
                        };
                    }
                    ToolStep::Point1 { paper_mm: a, .. } => {
                        *action = Some(EditorAction::AddDrafting {
                            tool: ws.tool,
                            a,
                            b: click_paper,
                        });
                        ws.step = ToolStep::Idle;
                    }
                    _ => ws.step = ToolStep::Idle,
                }
            }
            DrawTool::DraftText => {
                *action = Some(EditorAction::AddDrafting {
                    tool: DrawTool::DraftText,
                    a: click_paper,
                    b: click_paper,
                });
                ws.tool = DrawTool::Select;
            }
        }
    }

    fn handle_editor_action(&mut self, action: EditorAction) {
        let Some(canvas) = self.drawing_workspace.canvas.clone() else {
            return;
        };
        let dir = canvas.directory.clone();
        let expected = canvas.head.revision_id;
        let current_views = || -> (Vec<EditableView>, Vec<EditableSection>, Vec<EditableDetail>) {
            let views = canvas
                .views
                .iter()
                .filter(|v| v.kind == CanvasViewKind::Placed)
                .map(|v| EditableView {
                    id: Some(v.id),
                    plane: v.plane.clone().unwrap_or_else(|| "front".into()),
                    scale_denominator: v.scale_denominator,
                    origin: v.origin,
                    title: v.title.clone(),
                })
                .collect();
            let sections = canvas
                .views
                .iter()
                .filter(|v| v.kind == CanvasViewKind::Section)
                .map(|v| EditableSection {
                    id: Some(v.id),
                    plane: v.plane.clone().unwrap_or_else(|| "right".into()),
                    cut_mm: v.cut_mm.unwrap_or(0.0),
                    side: v.cut_side.clone().unwrap_or_else(|| "positive".into()),
                    scale_denominator: v.scale_denominator,
                    origin: v.origin,
                    title: v.title.clone(),
                })
                .collect();
            let details = canvas
                .views
                .iter()
                .filter(|v| v.kind == CanvasViewKind::Detail)
                .filter_map(|v| {
                    Some(EditableDetail {
                        id: Some(v.id),
                        parent: v.parent_id?,
                        center_paper_mm: v.detail_center_mm?,
                        radius_mm: v.detail_radius_mm?,
                        scale_denominator: v.scale_denominator,
                        origin: v.origin,
                        title: v.title.clone(),
                    })
                })
                .collect();
            (views, sections, details)
        };

        match action {
            EditorAction::Refresh => self.refresh_open_drawing(dir, expected),
            EditorAction::Publish => self.commit_publish(dir, expected),
            EditorAction::Export(fmt) => self.export_open_drawing(fmt),
            EditorAction::DeleteSelected => match self.drawing_workspace.selected.clone() {
                Some(SheetSelection::View(id)) => {
                    if canvas
                        .views
                        .iter()
                        .find(|v| v.id == id)
                        .is_some_and(|v| v.kind != CanvasViewKind::Primary)
                    {
                        self.handle_editor_action(EditorAction::DeleteView(id));
                    }
                }
                Some(SheetSelection::Table(id)) => {
                    self.handle_editor_action(EditorAction::DeleteTable(id));
                }
                Some(SheetSelection::Dimension(id)) => {
                    self.handle_editor_action(EditorAction::DeleteDimension(id));
                }
                Some(SheetSelection::Mark(id)) => {
                    self.handle_editor_action(EditorAction::DeleteMark(id));
                }
                None => {}
            },
            EditorAction::MoveView(id, origin) => {
                self.commit_view_origins(
                    dir,
                    expected,
                    vec![ViewOrigin {
                        id,
                        paper_origin_mm: origin,
                    }],
                );
            }
            EditorAction::MoveTable(id, origin) => {
                let mut extras = canvas.extras.clone();
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == id) {
                    tbl.origin_mm = origin;
                    self.commit_extras(dir, extras, false, "Table moved.");
                }
            }
            EditorAction::AlignTable(id, anchor) => {
                let [sheet_w, sheet_h] = canvas
                    .head
                    .furniture
                    .as_ref()
                    .map_or([297.0, 420.0], |f| f.size.size_mm());
                let inset = canvas
                    .head
                    .furniture
                    .as_ref()
                    .map_or(DEFAULT_FRAME_INSET_MM, |f| f.frame_inset_mm);
                let mut extras = canvas.extras.clone();
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == id) {
                    let tw = tbl.total_width_mm();
                    let th = tbl.total_height_mm();
                    let x = (sheet_w - inset - tw - 2.0).max(inset + 2.0);
                    let y = match anchor {
                        TableAnchor::TopRight => sheet_h - inset - 2.0,
                        TableAnchor::AboveTitleBlock => {
                            (inset + TITLE_BLOCK_HEIGHT_MM + th + 2.0).min(sheet_h - inset - 2.0)
                        }
                    };
                    tbl.origin_mm = [((x * 10.0).round()) / 10.0, ((y * 10.0).round()) / 10.0];
                    self.commit_extras(dir, extras, false, "Table aligned.");
                }
            }
            EditorAction::MoveDimension(id, offset_mm) => {
                let mut extras = canvas.extras.clone();
                if let Some(dim) = extras.dimensions.iter_mut().find(|d| d.id == id) {
                    dim.offset_mm = offset_mm;
                    self.commit_extras(dir, extras, false, "Dimension moved.");
                }
            }
            EditorAction::MoveMark(id, text_rel_mm) => {
                let mut extras = canvas.extras.clone();
                if let Some(mark) = extras.marks.iter_mut().find(|m| m.id == id) {
                    mark.text_rel_mm = text_rel_mm;
                    self.commit_extras(dir, extras, false, "Mark moved.");
                }
            }
            EditorAction::AddView {
                plane,
                scale,
                origin,
                title,
            } => {
                let (mut views, sections, details) = current_views();
                views.push(EditableView {
                    id: None,
                    plane,
                    scale_denominator: scale,
                    origin,
                    title: (!title.trim().is_empty()).then_some(title),
                });
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    None,
                    "View added.",
                );
            }
            EditorAction::AddSection {
                parent_view_id,
                a_paper_mm,
                b_paper_mm,
                plane,
                cut_mm,
                side,
                arrow_side,
                origin,
            } => {
                let (views, mut sections, details) = current_views();
                let Ok(new_sec_uuid) = beamcraft_host::ids::IdSource::system().next_id() else {
                    return;
                };
                let Ok(section_id) = DrawingViewId::parse(&new_sec_uuid.to_string()) else {
                    return;
                };
                let label = self.drawing_workspace.section_label.trim().to_uppercase();
                let label = if label.is_empty() {
                    "A".to_owned()
                } else {
                    label
                };
                sections.push(EditableSection {
                    id: Some(section_id),
                    plane,
                    cut_mm,
                    side,
                    scale_denominator: self.drawing_workspace.section_scale,
                    origin,
                    title: Some(format!("SECTION {label}-{label}")),
                });
                let mut extras = canvas.extras.clone();
                if let Some(parent) = canvas.views.iter().find(|v| v.id == parent_view_id) {
                    extras.section_callouts.push(SectionCallout {
                        id: format!("sec-{}", extras.section_callouts.len() + 1),
                        parent_view_id,
                        section_id,
                        a_rel_mm: [
                            a_paper_mm[0] - parent.origin[0],
                            a_paper_mm[1] - parent.origin[1],
                        ],
                        b_rel_mm: [
                            b_paper_mm[0] - parent.origin[0],
                            b_paper_mm[1] - parent.origin[1],
                        ],
                        label,
                        arrow_side,
                    });
                }
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    Some(extras),
                    "Section view created.",
                );
            }
            EditorAction::AddDetail {
                parent_view_id,
                center_paper_mm,
                radius_mm,
                origin,
            } => {
                let (views, sections, mut details) = current_views();
                let title = self.drawing_workspace.detail_label.trim().to_owned();
                details.push(EditableDetail {
                    id: None,
                    parent: parent_view_id,
                    center_paper_mm,
                    radius_mm,
                    scale_denominator: self.drawing_workspace.detail_scale,
                    origin,
                    title: (!title.is_empty()).then_some(title),
                });
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    None,
                    "Detail view created.",
                );
            }
            EditorAction::RescaleView(id, new_scale) => {
                let (mut views, mut sections, mut details) = current_views();
                for v in &mut views {
                    if v.id == Some(id) {
                        v.scale_denominator = new_scale;
                    }
                }
                for s in &mut sections {
                    if s.id == Some(id) {
                        s.scale_denominator = new_scale;
                    }
                }
                for d in &mut details {
                    if d.id == Some(id) {
                        d.scale_denominator = new_scale;
                    }
                }
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    None,
                    "View scale updated.",
                );
            }
            EditorAction::DeleteView(id) => {
                let (mut views, mut sections, mut details) = current_views();
                views.retain(|v| v.id != Some(id));
                sections.retain(|s| s.id != Some(id));
                details.retain(|d| d.id != Some(id) && d.parent != id);
                let mut extras = canvas.extras.clone();
                extras
                    .section_callouts
                    .retain(|c| c.section_id != id && c.parent_view_id != id);
                extras.dimensions.retain(|d| d.view_id != id);
                extras.marks.retain(|m| m.view_id != id);
                self.drawing_workspace.selected = None;
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    Some(extras),
                    "View deleted.",
                );
            }
            EditorAction::AddDimension {
                view_id,
                a_paper_mm,
                b_paper_mm,
                orientation,
                offset_mm,
            } => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let mut extras = canvas.extras.clone();
                    let next_id = format!("dim-{}", extras.dimensions.len() + 1);
                    extras.dimensions.push(ViewDimension {
                        id: next_id,
                        view_id,
                        orientation,
                        from_rel_mm: [
                            a_paper_mm[0] - view.origin[0],
                            a_paper_mm[1] - view.origin[1],
                        ],
                        to_rel_mm: [
                            b_paper_mm[0] - view.origin[0],
                            b_paper_mm[1] - view.origin[1],
                        ],
                        offset_mm,
                        decimal_places: self.drawing_workspace.dim_decimals,
                        prefix: self.drawing_workspace.dim_prefix.clone(),
                        suffix: String::new(),
                    });
                    self.commit_extras(dir, extras, false, "Dimension added.");
                }
            }
            EditorAction::DeleteDimension(id) => {
                let mut extras = canvas.extras.clone();
                extras.dimensions.retain(|d| d.id != id);
                self.drawing_workspace.selected = None;
                self.commit_extras(dir, extras, false, "Dimension deleted.");
            }
            EditorAction::AddMark {
                view_id,
                element_id,
                anchor_paper_mm,
                text_paper_mm,
                text,
            } => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let mut extras = canvas.extras.clone();
                    let next_id = format!("mrk-{}", extras.marks.len() + 1);
                    extras.marks.push(DrawingMark {
                        id: next_id,
                        view_id,
                        element_id,
                        anchor_rel_mm: [
                            anchor_paper_mm[0] - view.origin[0],
                            anchor_paper_mm[1] - view.origin[1],
                        ],
                        text_rel_mm: [
                            text_paper_mm[0] - view.origin[0],
                            text_paper_mm[1] - view.origin[1],
                        ],
                        text,
                        text_height_mm: 3.0,
                        frame: self.drawing_workspace.mark_frame,
                    });
                    self.commit_extras(dir, extras, false, "Part mark added.");
                }
            }
            EditorAction::DeleteMark(id) => {
                let mut extras = canvas.extras.clone();
                extras.marks.retain(|m| m.id != id);
                self.drawing_workspace.selected = None;
                self.commit_extras(dir, extras, false, "Part mark deleted.");
            }
            EditorAction::PlaceTableTopRight => {
                let [sheet_w, sheet_h] = canvas
                    .head
                    .furniture
                    .as_ref()
                    .map_or([297.0, 420.0], |f| f.size.size_mm());
                let inset = canvas
                    .head
                    .furniture
                    .as_ref()
                    .map_or(DEFAULT_FRAME_INSET_MM, |f| f.frame_inset_mm);
                let origin = [
                    (sheet_w - inset - 140.0).max(inset + 2.0),
                    sheet_h - inset - 2.0,
                ];
                self.insert_configured_table(dir, canvas.extras, origin);
            }
            EditorAction::PlaceTableAt(origin) => {
                self.insert_configured_table(dir, canvas.extras, origin);
            }
            EditorAction::RefreshTables => {
                self.commit_extras(dir, canvas.extras, true, "Tables refreshed from model.");
            }
            EditorAction::DeleteTable(id) => {
                let mut extras = canvas.extras.clone();
                extras.tables.retain(|t| t.id != id);
                self.drawing_workspace.selected = None;
                self.commit_extras(dir, extras, false, "Table removed.");
            }
            EditorAction::AddCustomTableRow(id) => {
                let mut extras = canvas.extras.clone();
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == id) {
                    let n = tbl.rows.len() + 1;
                    tbl.rows.push(vec![n.to_string(), format!("NOTE {n}")]);
                    self.commit_extras(dir, extras, false, "Row added.");
                }
            }
            EditorAction::ToggleAutoMarks(show) => {
                let mut extras = canvas.extras.clone();
                extras.show_auto_marks = show;
                self.commit_extras(dir, extras, false, "Mark display updated.");
            }
            EditorAction::ApplySheet => {
                let inset = self
                    .drawing_workspace
                    .sheet_frame
                    .trim()
                    .parse::<f64>()
                    .unwrap_or(DEFAULT_FRAME_INSET_MM);
                let paper = Paper {
                    size: self.drawing_workspace.sheet_size,
                    frame_inset_mm: inset,
                    project: self.drawing_workspace.sheet_project.clone(),
                    author: self.drawing_workspace.sheet_author.clone(),
                };
                self.commit_sheet_spec(dir, expected, paper);
            }
            EditorAction::AddDrafting { tool, a, b } => {
                let mut layers = canvas.layers.clone();
                let layer_id = if let Some(first) = layers.first() {
                    first.id
                } else {
                    let Ok(uid) = beamcraft_host::ids::IdSource::system().next_id() else {
                        return;
                    };
                    let Ok(lid) = DraftingEntityId::parse(&uid.to_string()) else {
                        return;
                    };
                    layers.push(CanvasLayer {
                        id: lid,
                        name: "DRAFTING".to_owned(),
                        visible: true,
                    });
                    lid
                };
                let Ok(euid) = beamcraft_host::ids::IdSource::system().next_id() else {
                    return;
                };
                let Ok(eid) = DraftingEntityId::parse(&euid.to_string()) else {
                    return;
                };
                let round1 = |v: f64| (v * 10.0).round() / 10.0;
                let (kind, coordinates, payload) = match tool {
                    DrawTool::DraftLine => (
                        "line",
                        vec![round1(a[0]), round1(a[1]), round1(b[0]), round1(b[1])],
                        None,
                    ),
                    DrawTool::DraftRect => (
                        "rectangle",
                        vec![round1(a[0]), round1(a[1]), round1(b[0]), round1(b[1])],
                        None,
                    ),
                    DrawTool::DraftCircle => {
                        let r = (b[0] - a[0]).hypot(b[1] - a[1]).max(1.0);
                        ("circle", vec![round1(a[0]), round1(a[1]), round1(r)], None)
                    }
                    DrawTool::DraftText => (
                        "text",
                        vec![round1(a[0]), round1(a[1]), 3.5, 0.0],
                        Some(self.drawing_workspace.draft_text.clone()),
                    ),
                    _ => return,
                };
                let mut drafting = canvas.drafting.clone();
                drafting.push(CanvasDrafting {
                    id: eid,
                    kind: kind.to_owned(),
                    layer: layer_id,
                    line_type: "continuous".to_owned(),
                    coordinates,
                    payload,
                });
                self.commit_drafting(dir, expected, layers, drafting, "Drafting object added.");
            }
        }
    }

    fn insert_configured_table(
        &mut self,
        dir: PathBuf,
        mut extras: DrawingExtras,
        origin_mm: [f64; 2],
    ) {
        let source = self.drawing_workspace.table_source.clone();
        let scope = self.drawing_workspace.table_scope;
        let id = format!("tbl-{}", extras.tables.len() + 1);
        let (title, headers, col_widths_mm, rows, refresh) = match &source {
            DrawingTableSource::Custom => (
                "GENERAL NOTES".to_owned(),
                vec!["NO".to_owned(), "DESCRIPTION".to_owned()],
                vec![14.0, 86.0],
                vec![
                    vec!["1".into(), "ALL DIMENSIONS IN MILLIMETRES".into()],
                    vec!["2".into(), "WELDING PER PROJECT SPECIFICATION".into()],
                ],
                false,
            ),
            DrawingTableSource::PartList => (
                "PART LIST".to_owned(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true,
            ),
            DrawingTableSource::MaterialSummary => (
                "MATERIAL SUMMARY".to_owned(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true,
            ),
            DrawingTableSource::AssemblyList => (
                "ASSEMBLY LIST".to_owned(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true,
            ),
            DrawingTableSource::Schedule { name } => (
                name.to_uppercase(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true,
            ),
        };
        extras.tables.push(DrawingTable {
            id,
            title,
            source,
            scope,
            origin_mm: [
                (origin_mm[0] * 10.0).round() / 10.0,
                (origin_mm[1] * 10.0).round() / 10.0,
            ],
            headers,
            col_widths_mm,
            rows,
            totals: None,
            row_height_mm: 5.5,
            header_height_mm: 6.5,
            text_height_mm: 2.4,
            show_title: true,
        });
        self.commit_extras(dir, extras, refresh, "Table inserted on sheet.");
    }
}

#[derive(Clone, Copy)]
enum TableAnchor {
    TopRight,
    AboveTitleBlock,
}

enum EditorAction {
    Refresh,
    Publish,
    Export(Format),
    DeleteSelected,
    MoveView(DrawingViewId, [f64; 2]),
    MoveTable(String, [f64; 2]),
    AlignTable(String, TableAnchor),
    MoveDimension(String, f64),
    MoveMark(String, [f64; 2]),
    AddView {
        plane: String,
        scale: f64,
        origin: [f64; 2],
        title: String,
    },
    AddSection {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
        side: String,
        arrow_side: f64,
        origin: [f64; 2],
    },
    AddDetail {
        parent_view_id: DrawingViewId,
        center_paper_mm: [f64; 2],
        radius_mm: f64,
        origin: [f64; 2],
    },
    RescaleView(DrawingViewId, f64),
    DeleteView(DrawingViewId),
    AddDimension {
        view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        orientation: DimOrientation,
        offset_mm: f64,
    },
    DeleteDimension(String),
    AddMark {
        view_id: DrawingViewId,
        element_id: Option<ElementId>,
        anchor_paper_mm: [f64; 2],
        text_paper_mm: [f64; 2],
        text: String,
    },
    DeleteMark(String),
    PlaceTableTopRight,
    PlaceTableAt([f64; 2]),
    RefreshTables,
    DeleteTable(String),
    AddCustomTableRow(String),
    ToggleAutoMarks(bool),
    ApplySheet,
    AddDrafting {
        tool: DrawTool,
        a: [f64; 2],
        b: [f64; 2],
    },
}

/// Shared native ribbon icon button for Drawing Mode.
fn drw_tool_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let palette = Palette::current(ui);
    let label_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.0), palette.text)
        .size()
        .x;
    let response = ui.add_enabled(
        enabled,
        egui::Button::new("")
            .min_size(vec2((label_width + 10.0).max(46.0), 42.0))
            .fill(if active {
                palette.select
            } else {
                Color32::TRANSPARENT
            })
            .stroke(Stroke::NONE)
            .corner_radius(4),
    );
    let rect = response.rect;
    let painter = ui.painter();
    let radius = egui::CornerRadius::same(4);
    if active {
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::BRAND),
            StrokeKind::Inside,
        );
        painter.line_segment(
            [
                pos2(rect.left() + 4.0, rect.top() + 1.0),
                pos2(rect.right() - 4.0, rect.top() + 1.0),
            ],
            Stroke::new(2.0, theme::BRAND),
        );
    } else if enabled && response.hovered() {
        painter.rect_filled(rect, radius, palette.head);
    }
    let alpha = if enabled { 1.0 } else { 0.35 };
    let line = if active { theme::BRAND } else { palette.line };
    let icon_rect = Rect::from_center_size(rect.center() - vec2(0.0, 6.5), vec2(18.0, 18.0));
    let mut faint = painter.clone();
    faint.multiply_opacity(alpha);
    theme::paint_icon(&faint, icon_rect, icon, line);
    faint.text(
        rect.center_bottom() - vec2(0.0, 8.5),
        egui::Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.0),
        palette.text,
    );
    response
}

fn tab_pill(ui: &mut Ui, icon: Icon, label: &str, active: bool, closable: bool) -> (bool, bool) {
    let palette = Palette::current(ui);
    let mut clicked = false;
    let mut closed = false;
    egui::Frame::new()
        .fill(if active {
            palette.surface
        } else {
            Color32::TRANSPARENT
        })
        .stroke(if active {
            Stroke::new(1.0, palette.rule)
        } else {
            Stroke::NONE
        })
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                theme::icon(
                    ui,
                    icon,
                    13.0,
                    if active { theme::BRAND } else { palette.muted },
                );
                let text = RichText::new(label).size(11.5).color(if active {
                    palette.text
                } else {
                    palette.muted
                });
                if ui.add(egui::Button::new(text).frame(false)).clicked() {
                    clicked = true;
                }
                if closable
                    && ui
                        .add(
                            egui::Button::new(RichText::new("×").size(12.0).color(palette.muted))
                                .frame(false),
                        )
                        .clicked()
                {
                    closed = true;
                }
            });
        });
    (clicked, closed)
}

pub(crate) fn draw_browser_item(
    ui: &mut Ui,
    icon: Icon,
    name: &str,
    badge: &str,
    stale: bool,
    open: bool,
) -> egui::Response {
    let palette = Palette::current(ui);
    let (rect, response) = ui.allocate_exact_size(
        vec2((ui.available_width() - kit::FIT).max(40.0), kit::ROW_HEIGHT),
        Sense::click(),
    );
    let painter = ui.painter();
    if open {
        painter.rect_filled(rect, 3, palette.select);
        painter.rect_filled(
            Rect::from_min_size(
                rect.left_top() + vec2(0.0, 3.0),
                vec2(3.0, rect.height() - 6.0),
            ),
            1,
            palette.link,
        );
    } else if response.hovered() {
        painter.rect_filled(rect, 3, palette.head);
    }
    theme::paint_icon(
        painter,
        Rect::from_center_size(
            pos2(rect.left() + 14.0, rect.center().y),
            egui::Vec2::splat(15.0),
        ),
        icon,
        if open { palette.link } else { palette.muted },
    );
    if stale {
        painter.circle_filled(
            pos2(rect.right() - 8.0, rect.center().y),
            3.0,
            Color32::from_rgb(0xD9, 0x77, 0x06),
        );
    } else if !badge.is_empty() {
        painter.text(
            pos2(rect.right() - 6.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            badge,
            FontId::proportional(10.0),
            palette.muted,
        );
    }
    painter
        .with_clip_rect(Rect::from_min_max(
            rect.min,
            pos2(rect.right() - 28.0, rect.max.y),
        ))
        .text(
            pos2(rect.left() + 26.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            name,
            FontId::proportional(12.0),
            if open { palette.link } else { palette.text },
        );
    response
}

fn paper_to_screen(p: [f64; 2], center: Pos2, pan: [f64; 2], zoom: f32) -> Pos2 {
    pos2(
        center.x + ((p[0] - pan[0]) as f32) * zoom,
        center.y - ((p[1] - pan[1]) as f32) * zoom,
    )
}

fn screen_to_paper(s: Pos2, center: Pos2, pan: [f64; 2], zoom: f32) -> [f64; 2] {
    [
        pan[0] + f64::from((s.x - center.x) / zoom),
        pan[1] - f64::from((s.y - center.y) / zoom),
    ]
}

fn dim_orientation_for(tool: DrawTool) -> DimOrientation {
    match tool {
        DrawTool::DimHorizontal => DimOrientation::Horizontal,
        DrawTool::DimVertical => DimOrientation::Vertical,
        _ => DimOrientation::Aligned,
    }
}

fn compute_dim_offset(
    a: [f64; 2],
    b: [f64; 2],
    click: [f64; 2],
    orientation: DimOrientation,
) -> f64 {
    match orientation {
        DimOrientation::Horizontal => {
            let hi = a[1].max(b[1]);
            let lo = a[1].min(b[1]);
            if click[1] >= 0.5 * (hi + lo) {
                (click[1] - hi).max(4.0)
            } else {
                (click[1] - lo).min(-4.0)
            }
        }
        DimOrientation::Vertical => {
            let hi = a[0].max(b[0]);
            let lo = a[0].min(b[0]);
            if click[0] >= 0.5 * (hi + lo) {
                (click[0] - hi).max(4.0)
            } else {
                (click[0] - lo).min(-4.0)
            }
        }
        DimOrientation::Aligned => {
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = dx.hypot(dy);
            if len < 0.05 {
                return 8.0;
            }
            let nx = -dy / len;
            let ny = dx / len;
            let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
            (click[0] - mid[0]) * nx + (click[1] - mid[1]) * ny
        }
    }
}

fn nearest_snap(
    point: [f64; 2],
    candidates: &[(DrawingViewId, [f64; 2])],
    max_dist_mm: f64,
) -> Option<(DrawingViewId, [f64; 2])> {
    let mut best: Option<(DrawingViewId, [f64; 2], f64)> = None;
    for &(vid, cand) in candidates {
        let d = (cand[0] - point[0]).hypot(cand[1] - point[1]);
        if d <= max_dist_mm && best.is_none_or(|(_, _, bd)| d < bd) {
            best = Some((vid, cand, d));
        }
    }
    best.map(|(vid, pt, _)| (vid, pt))
}

fn find_view_at(
    canvas: &DrawingCanvas,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<DrawingViewId> {
    hit_test_view(canvas, point, view_origin).map(|v| v.id)
}

fn hit_test_view<'a>(
    canvas: &'a DrawingCanvas,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<&'a CanvasView> {
    for view in &canvas.views {
        let orig = view_origin(view);
        let dx = orig[0] - view.origin[0];
        let dy = orig[1] - view.origin[1];
        if let Some([lx, ly, hx, hy]) = view.bounds_mm {
            let pad = 6.0;
            if point[0] >= lx + dx - pad
                && point[0] <= hx + dx + pad
                && point[1] >= ly + dy - pad
                && point[1] <= hy + dy + pad
            {
                return Some(view);
            }
        } else if (point[0] - orig[0]).hypot(point[1] - orig[1]) <= 12.0 {
            return Some(view);
        }
    }
    None
}

fn hit_test_table(canvas: &DrawingCanvas, point: [f64; 2]) -> Option<&DrawingTable> {
    for table in canvas.extras.tables.iter().rev() {
        let x0 = table.origin_mm[0];
        let y_top = table.origin_mm[1];
        let w = table.total_width_mm();
        let h = table.total_height_mm();
        if point[0] >= x0 && point[0] <= x0 + w && point[1] <= y_top && point[1] >= y_top - h {
            return Some(table);
        }
    }
    None
}

fn hit_test_dimension_ref<'a>(
    canvas: &'a DrawingCanvas,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<&'a ViewDimension> {
    for dim in &canvas.extras.dimensions {
        let Some(view) = canvas.views.iter().find(|v| v.id == dim.view_id) else {
            continue;
        };
        let orig = view_origin(view);
        let a = [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]];
        let b = [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]];
        if let Some((la, lb, _)) =
            dimension_geometry(a, b, dim.orientation, dim.offset_mm, view.scale_denominator)
            && point_to_segment_dist(point, la, lb) <= 3.5
        {
            return Some(dim);
        }
    }
    None
}

fn hit_test_mark_ref<'a>(
    canvas: &'a DrawingCanvas,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<&'a DrawingMark> {
    for mark in &canvas.extras.marks {
        let Some(view) = canvas.views.iter().find(|v| v.id == mark.view_id) else {
            continue;
        };
        let orig = view_origin(view);
        let anchor = [
            orig[0] + mark.anchor_rel_mm[0],
            orig[1] + mark.anchor_rel_mm[1],
        ];
        let pos = [orig[0] + mark.text_rel_mm[0], orig[1] + mark.text_rel_mm[1]];
        if point_to_segment_dist(point, anchor, pos) <= 4.0
            || (point[0] - pos[0]).hypot(point[1] - pos[1]) <= 10.0
        {
            return Some(mark);
        }
    }
    None
}

fn nearest_element_in_view(view: &CanvasView, point: [f64; 2]) -> Option<ElementId> {
    let mut best: Option<(ElementId, f64)> = None;
    for edge in &view.edges {
        let d = point_to_segment_dist(point, edge.paper_mm[0], edge.paper_mm[1]);
        if best.is_none_or(|(_, bd)| d < bd) {
            best = Some((edge.element_id, d));
        }
    }
    best.map(|(id, _)| id)
}

fn point_to_segment_dist(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-9 {
        return (p[0] - a[0]).hypot(p[1] - a[1]);
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len_sq).clamp(0.0, 1.0);
    let proj = [a[0] + t * dx, a[1] + t * dy];
    (p[0] - proj[0]).hypot(p[1] - proj[1])
}

fn paint_table_2d(
    painter: &egui::Painter,
    table: &DrawingTable,
    origin: [f64; 2],
    to_screen: &dyn Fn([f64; 2]) -> Pos2,
    zoom: f32,
    selected: bool,
) {
    let x0 = origin[0];
    let y_top = origin[1];
    let width = table.total_width_mm();
    let total_h = table.total_height_mm();
    let y_bottom = y_top - total_h;
    let outer = Rect::from_min_max(to_screen([x0, y_top]), to_screen([x0 + width, y_bottom]));
    painter.rect_filled(outer, 0.0, Color32::WHITE);
    let border_color = if selected {
        theme::BRAND
    } else {
        Color32::BLACK
    };
    let grid_stroke = Stroke::new(0.8, Color32::from_gray(50));
    painter.rect_stroke(
        outer,
        0.0,
        Stroke::new(if selected { 1.8 } else { 1.1 }, border_color),
        StrokeKind::Inside,
    );

    let font_px = ((table.text_height_mm as f32) * zoom).clamp(6.0, 14.0);
    let mut y = y_top;
    if table.show_title {
        let next_y = y - table.header_height_mm;
        let title_r = Rect::from_min_max(to_screen([x0, y]), to_screen([x0 + width, next_y]));
        painter.rect_filled(title_r, 0.0, Color32::from_gray(236));
        painter.line_segment(
            [to_screen([x0, next_y]), to_screen([x0 + width, next_y])],
            grid_stroke,
        );
        painter.text(
            to_screen([x0 + 1.5, 0.5 * (y + next_y)]),
            egui::Align2::LEFT_CENTER,
            &table.title,
            FontId::proportional(font_px * 1.05),
            Color32::BLACK,
        );
        y = next_y;
    }

    let grid_top = y;
    let mut cx = x0;
    for w in &table.col_widths_mm {
        cx += *w;
        if cx < x0 + width - 0.1 {
            painter.line_segment(
                [to_screen([cx, grid_top]), to_screen([cx, y_bottom])],
                grid_stroke,
            );
        }
    }

    if !table.headers.is_empty() {
        let next_y = y - table.header_height_mm;
        let hdr_r = Rect::from_min_max(to_screen([x0, y]), to_screen([x0 + width, next_y]));
        painter.rect_filled(hdr_r, 0.0, Color32::from_gray(244));
        painter.line_segment(
            [to_screen([x0, next_y]), to_screen([x0 + width, next_y])],
            grid_stroke,
        );
        let mut col_x = x0;
        for (idx, h) in table.headers.iter().enumerate() {
            let cw = table.col_widths_mm.get(idx).copied().unwrap_or(20.0);
            painter.text(
                to_screen([col_x + 1.5, 0.5 * (y + next_y)]),
                egui::Align2::LEFT_CENTER,
                h,
                FontId::proportional(font_px * 0.92),
                Color32::BLACK,
            );
            col_x += cw;
        }
        y = next_y;
    }

    for row in &table.rows {
        let next_y = y - table.row_height_mm;
        painter.line_segment(
            [to_screen([x0, next_y]), to_screen([x0 + width, next_y])],
            Stroke::new(0.6, Color32::from_gray(110)),
        );
        let mut col_x = x0;
        for (idx, cw) in table.col_widths_mm.iter().enumerate() {
            if let Some(cell) = row.get(idx) {
                painter.text(
                    to_screen([col_x + 1.5, 0.5 * (y + next_y)]),
                    egui::Align2::LEFT_CENTER,
                    cell,
                    FontId::proportional(font_px * 0.9),
                    Color32::from_gray(20),
                );
            }
            col_x += *cw;
        }
        y = next_y;
    }

    if let Some(totals) = &table.totals {
        let next_y = y - table.row_height_mm;
        let tot_r = Rect::from_min_max(to_screen([x0, y]), to_screen([x0 + width, next_y]));
        painter.rect_filled(tot_r, 0.0, Color32::from_gray(240));
        let mut col_x = x0;
        for (idx, cw) in table.col_widths_mm.iter().enumerate() {
            if let Some(cell) = totals.get(idx) {
                painter.text(
                    to_screen([col_x + 1.5, 0.5 * (y + next_y)]),
                    egui::Align2::LEFT_CENTER,
                    cell,
                    FontId::proportional(font_px * 0.95),
                    Color32::BLACK,
                );
            }
            col_x += *cw;
        }
    }
}
