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
    DimArrowStyle, DimOrientation, DimTextPlacement, DimUnits, DrawingColorMode, DrawingExtras,
    DrawingKind, DrawingMark, DrawingRevision, DrawingTable, DrawingTableScope, DrawingTableSource,
    GridBubbleMode, LeaderMode, LineAppearance, LineColor, LineStyle, MarkElement, MarkFrame,
    PartRepresentation, SectionCallout, ViewDimension, ViewDisplaySettings, ViewLabelAlign,
    ViewLabelPosition, angular_dim_geometry, dimension_geometry, radial_dim_geometry,
    witness_segment,
};
use beamcraft_commands::drawing::operations::Format;
use beamcraft_commands::worker::{
    self, CanvasDrafting, CanvasLayer, CanvasPartInfo, CanvasView, CanvasViewKind,
    CreateDrawingRequest, DrawingCanvas, DrawingChange, DrawingSheetExport, DrawingSummary,
    EdgeLineKind, EditDrawing, EditableDetail, EditableSection, EditableView, Paper,
    RefreshDrawingRequest, SaveDrawingDrafting, SaveDrawingExtras, SaveDrawingViews,
    format_part_mark_elements, generate_auto_dimensions,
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
    DimAngular,
    DimRadial,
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
                "Select or drag views, dimensions, marks and tables. Press D for Dimension (DI), F to fit, Del to delete."
            }
            Self::AddView => "Click on the sheet where you want to place the new view.",
            Self::AddSection => match step {
                ToolStep::Idle => {
                    "Section (1/5): Click the first point of the cut line across a view."
                }
                ToolStep::Point1 { .. } => {
                    "Section (2/5): Click the second point of the cut line (Shift snaps H/V)."
                }
                ToolStep::SectionDepth1 { .. } => {
                    "Section (3/5): Click on the side you want to look toward (sets viewing direction & forward depth)."
                }
                ToolStep::SectionDepth2 { .. } => {
                    "Section (4/5): Click the back depth limit behind the cut line (or Enter for 0 mm behind)."
                }
                ToolStep::SectionPlace { .. } => {
                    "Section (5/5): Click on the sheet where to place the section view."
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
                    "Dimension (DI): Click first reference (End, Mid, Center, Grid or Edge)."
                }
                ToolStep::DimChain { points, .. } if points.len() < 2 => {
                    "Dimension (DI): Click second reference to measure (Space/Tab cycles H/V/Aligned)."
                }
                ToolStep::DimChain { .. } => {
                    "Chain: Click more references to continue chain, or click empty space / Enter / Right-click to place (Space: orient, Backspace: undo)."
                }
                _ => "Click references on a view to place a dimension chain.",
            },
            Self::DimAngular => match step {
                ToolStep::Idle => "Angular (1/4): Click the angle vertex inside a view.",
                ToolStep::DimAngular { ray_a: None, .. } => {
                    "Angular (2/4): Click a point along the first ray."
                }
                ToolStep::DimAngular { ray_b: None, .. } => {
                    "Angular (3/4): Click a point along the second ray."
                }
                ToolStep::DimAngular { .. } => {
                    "Angular (4/4): Click to set the dimension arc radius."
                }
                _ => "Click vertex and two rays to place an angular dimension.",
            },
            Self::DimRadial => match step {
                ToolStep::Idle => {
                    "Ø / R (1/3): Click circle centre (or hole center snap). Space toggles Ø / R."
                }
                ToolStep::DimRadial { rim: None, .. } => {
                    "Ø / R (2/3): Click point on circle rim. Space toggles Ø / R."
                }
                ToolStep::DimRadial { .. } => {
                    "Ø / R (3/3): Click where to place the leader text. Space toggles Ø / R."
                }
                _ => "Click centre and rim to place a diameter or radial dimension.",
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
    /// Tekla-style section step 3: pick viewing side & forward depth (`depth_forward_mm`).
    SectionDepth1 {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
    },
    /// Tekla-style section step 4: pick back depth limit (`depth_behind_mm`) behind the cut line.
    SectionDepth2 {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
        side: String,
        arrow_side: f64,
        depth_forward_mm: f64,
    },
    SectionPlace {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
        side: String,
        arrow_side: f64,
        depth_forward_mm: Option<f64>,
        depth_behind_mm: f64,
    },
    DetailPlace {
        parent_view_id: DrawingViewId,
        center_paper_mm: [f64; 2],
        radius_mm: f64,
    },
    /// Continuous BIMCraft-style dimension chain: click 2..N references, then click empty space
    /// (or press Enter / right-click) to place all aligned segments at once.
    DimChain {
        view_id: DrawingViewId,
        points: Vec<[f64; 2]>,
        forced_orient: Option<DimOrientation>,
        /// Optional fixed offset when continuing an existing dimension chain.
        locked_offset: Option<f64>,
    },
    /// 3-point angular dimension placement (`vertex`, `ray_a`, `ray_b`).
    DimAngular {
        view_id: DrawingViewId,
        vertex: [f64; 2],
        ray_a: Option<[f64; 2]>,
        ray_b: Option<[f64; 2]>,
    },
    /// Radial / diameter dimension placement (`center`, `rim`).
    DimRadial {
        view_id: DrawingViewId,
        center: [f64; 2],
        rim: Option<[f64; 2]>,
        is_diameter: bool,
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
    /// Model view whose visibility, view filters and depth drive a GA drawing.
    pub(crate) source_view_id: Option<beamcraft_model::id::Uuid7>,
    pub(crate) plane: String,
    pub(crate) sheet_size: Sheet,
    pub(crate) scale: String,
    pub(crate) project: String,
    pub(crate) author: String,
    pub(crate) include_second_view: bool,
    pub(crate) include_part_list: bool,
    /// When creating Single-part drawings from multiple selected parts, create one drawing per
    /// unique part position mark (Tekla standard) instead of duplicating identical parts.
    pub(crate) deduplicate_marks: bool,
}

impl Default for CreateForm {
    fn default() -> Self {
        Self {
            kind: DrawingKind::SinglePart,
            name: "PART 1".into(),
            assembly_name: None,
            element_ids: Vec::new(),
            source_view_id: None,
            plane: "front".into(),
            sheet_size: Sheet::A3,
            scale: "Auto".into(),
            project: "BEAMCRAFT".into(),
            author: "ENGINEER".into(),
            include_second_view: false,
            include_part_list: false,
            deduplicate_marks: true,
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
        view_id: DrawingViewId,
        a_paper: [f64; 2],
        b_paper: [f64; 2],
        vertex_paper: Option<[f64; 2]>,
        orientation: DimOrientation,
    },
    /// Dragging a witness anchor grip (`is_end == false` for `from`, `true` for `to`) to retarget
    /// an existing dimension to a new snapped reference point.
    MoveDimAnchor {
        id: String,
        view_id: DrawingViewId,
        is_end: bool,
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
    pending_dim_anchor: Option<(String, bool, [f64; 2])>,
    pending_mark_pos: Option<(String, [f64; 2])>,
    /// Tool settings.
    pub(crate) new_view_model_view: Option<beamcraft_model::id::Uuid7>,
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
    pub(crate) mark_leader: LeaderMode,
    pub(crate) dim_decimals: u8,
    pub(crate) dim_prefix: String,
    pub(crate) dim_units: DimUnits,
    pub(crate) dim_arrow: DimArrowStyle,
    pub(crate) table_source: DrawingTableSource,
    pub(crate) table_scope: DrawingTableScope,
    pub(crate) draft_text: String,
    /// Sheet furniture & drawing-level edit form synced from the open canvas.
    pub(crate) sheet_size: Sheet,
    pub(crate) sheet_landscape: bool,
    pub(crate) sheet_frame: String,
    pub(crate) sheet_project: String,
    pub(crate) sheet_author: String,
    pub(crate) title_1: String,
    pub(crate) title_2: String,
    pub(crate) title_3: String,
    pub(crate) sheet_number: String,
    /// Drawing-level default view settings editor buffer.
    pub(crate) default_view_edit: ViewDisplaySettings,
    /// Selected view edit buffer (Level 2 — View properties).
    view_edit_id: Option<DrawingViewId>,
    view_edit_title: String,
    view_edit_plane: String,
    view_edit_scale: String,
    view_edit_ox: String,
    view_edit_oy: String,
    view_edit_cut_mm: String,
    view_edit_cut_side: String,
    view_edit_depth_fwd: String,
    view_edit_depth_bwd: String,
    view_edit_cfg: ViewDisplaySettings,
    /// Selected dimension edit buffer (Level 3 — Dimension properties).
    dim_edit_id: Option<String>,
    dim_edit_orient: DimOrientation,
    dim_edit_arrow: DimArrowStyle,
    dim_edit_units: DimUnits,
    dim_edit_decimals: u8,
    dim_edit_text_h: String,
    dim_edit_placement: DimTextPlacement,
    dim_edit_show_val: bool,
    dim_edit_prefix: String,
    dim_edit_suffix: String,
    dim_edit_override: String,
    dim_edit_offset: String,
    dim_edit_fixed: bool,
    /// Selected mark edit buffer (Level 3 — Mark properties).
    mark_edit_id: Option<String>,
    mark_edit_text: String,
    mark_edit_frame: MarkFrame,
    mark_edit_leader: LeaderMode,
    mark_edit_text_h: String,
    mark_edit_opaque: bool,
    /// Selected table edit buffer (Level 3 — Table properties).
    table_edit_id: Option<String>,
    table_edit_title: String,
    table_edit_scope: DrawingTableScope,
    table_edit_text_h: String,
    table_edit_row_h: String,
    table_edit_show_title: bool,
    /// Revision quick-add form fields.
    rev_mark: String,
    rev_date: String,
    rev_author: String,
    rev_desc: String,
    /// Part currently highlighted from the Drawing Content Manager.
    pub(crate) highlighted_part: Option<ElementId>,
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
            browser_search: String::new(),
            list_loaded: false,
            list: Vec::new(),
            create: CreateForm::default(),
            canvas: None,
            tool: DrawTool::Select,
            step: ToolStep::Idle,
            selected: None,
            zoom_px_per_mm: 2.0,
            pan_paper_mm: [210.0, 148.5],
            fit_next: true,
            drag: None,
            pending_view_move: None,
            pending_table_move: None,
            pending_dim_offset: None,
            pending_dim_anchor: None,
            pending_mark_pos: None,
            new_view_model_view: None,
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
            mark_leader: LeaderMode::Always,
            dim_decimals: 0,
            dim_prefix: String::new(),
            dim_units: DimUnits::Millimetres,
            dim_arrow: DimArrowStyle::Tick,
            table_source: DrawingTableSource::PartList,
            table_scope: DrawingTableScope::DrawingElements,
            draft_text: "NOTE".into(),
            sheet_size: Sheet::A3,
            sheet_landscape: true,
            sheet_frame: "10".into(),
            sheet_project: "BEAMCRAFT".into(),
            sheet_author: "ENGINEER".into(),
            title_1: String::new(),
            title_2: String::new(),
            title_3: String::new(),
            sheet_number: "1".into(),
            default_view_edit: ViewDisplaySettings::default(),
            view_edit_id: None,
            view_edit_title: String::new(),
            view_edit_plane: "top".into(),
            view_edit_scale: "20".into(),
            view_edit_ox: "0".into(),
            view_edit_oy: "0".into(),
            view_edit_cut_mm: "0".into(),
            view_edit_cut_side: "positive".into(),
            view_edit_depth_fwd: String::new(),
            view_edit_depth_bwd: "0".into(),
            view_edit_cfg: ViewDisplaySettings::default(),
            dim_edit_id: None,
            dim_edit_orient: DimOrientation::Aligned,
            dim_edit_arrow: DimArrowStyle::Tick,
            dim_edit_units: DimUnits::Millimetres,
            dim_edit_decimals: 0,
            dim_edit_text_h: "2.8".into(),
            dim_edit_placement: DimTextPlacement::Above,
            dim_edit_show_val: true,
            dim_edit_prefix: String::new(),
            dim_edit_suffix: String::new(),
            dim_edit_override: String::new(),
            dim_edit_offset: "10".into(),
            dim_edit_fixed: false,
            mark_edit_id: None,
            mark_edit_text: String::new(),
            mark_edit_frame: MarkFrame::Underline,
            mark_edit_leader: LeaderMode::Always,
            mark_edit_text_h: "3.0".into(),
            mark_edit_opaque: true,
            table_edit_id: None,
            table_edit_title: String::new(),
            table_edit_scope: DrawingTableScope::DrawingElements,
            table_edit_text_h: "2.2".into(),
            table_edit_row_h: "5.0".into(),
            table_edit_show_title: true,
            rev_mark: "0".into(),
            rev_date: "2026-12-31".into(),
            rev_author: "ENG".into(),
            rev_desc: "Issued for review".into(),
            highlighted_part: None,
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
        self.sheet_landscape = canvas.extras.landscape;
        self.title_1.clone_from(&canvas.extras.title_1);
        self.title_2.clone_from(&canvas.extras.title_2);
        self.title_3.clone_from(&canvas.extras.title_3);
        self.sheet_number.clone_from(&canvas.extras.sheet_number);
        self.default_view_edit = canvas.extras.default_view_settings.clone();
        self.rev_mark = canvas.extras.revisions.len().to_string();
        // Force object edit buffers to refresh from updated canvas.
        self.view_edit_id = None;
        self.dim_edit_id = None;
        self.mark_edit_id = None;
        self.table_edit_id = None;

        let next_idx = canvas.extras.section_callouts.len();
        let letter = char::from(b'A' + (next_idx as u8 % 26));
        self.section_label = letter.to_string();
        self.detail_label = format!(
            "DETAIL {}",
            char::from(b'A' + (canvas.head.details.len() as u8 % 26))
        );
        let primary_scale = canvas
            .views
            .first()
            .map_or(canvas.head.primary.scale_denominator, |v| {
                v.scale_denominator
            });
        self.new_view_scale = primary_scale;
        self.section_scale = primary_scale;
        self.detail_scale = (primary_scale * 0.5).max(1.0);
    }
}

impl App {
    /// Switches left Project Browser to the `Drawings` tab and refreshes the list.
    pub(crate) fn focus_drawings_browser(&mut self) {
        self.views.tab = crate::views::BrowserTab::Drawings;
        self.ensure_drawing_export_dir();
        self.drawings_refresh_list();
    }

    fn plane_for_model_view(view: &beamcraft_engine::views::ModelView) -> &'static str {
        let [nx, ny, nz] = view.plane.normal();
        if nz.abs() >= nx.abs() && nz.abs() >= ny.abs() {
            "top"
        } else if ny.abs() >= nx.abs() {
            "front"
        } else {
            "right"
        }
    }

    /// Returns all steel parts (beams, columns, plates) currently visible in `view_id`,
    /// respecting its View Filters (`overlay.hidden()`), `hidden_kinds`, depth slab and work area.
    fn visible_elements_for_view(
        &self,
        view_id: Option<beamcraft_model::id::Uuid7>,
    ) -> Vec<ElementId> {
        let Some(loaded) = &self.loaded else {
            return Vec::new();
        };
        let view = view_id
            .and_then(|id| self.views.book.get(&id))
            .or_else(|| self.views.active_view());
        let hidden_by_filter = view
            .and_then(|v| self.views.overlays.get(&v.id))
            .map(|o| o.overlay.hidden());
        let mut out = Vec::new();
        for el in loaded.snapshot.elements() {
            if !matches!(
                el.kind,
                beamcraft_engine::ElementKind::Beam
                    | beamcraft_engine::ElementKind::Column
                    | beamcraft_engine::ElementKind::Plate
            ) {
                continue;
            }
            if hidden_by_filter.is_some_and(|set| set.contains(&el.id)) {
                continue;
            }
            if let Some(v) = view {
                if v.opacity == 0.0 || !v.shows_kind(el.kind) {
                    continue;
                }
                let b = el.full.world_bounds;
                if let Some(area) = v.work_area
                    && (b.max[0] < area.min[0]
                        || b.min[0] > area.max[0]
                        || b.max[1] < area.min[1]
                        || b.min[1] > area.max[1]
                        || b.max[2] < area.min[2]
                        || b.min[2] > area.max[2])
                {
                    continue;
                }
                if let Some([above, below]) = v.depth {
                    let mut min_d = f64::INFINITY;
                    let mut max_d = f64::NEG_INFINITY;
                    for x in [b.min[0], b.max[0]] {
                        for y in [b.min[1], b.max[1]] {
                            for z in [b.min[2], b.max[2]] {
                                let d = v.plane_distance([x, y, z]);
                                min_d = min_d.min(d);
                                max_d = max_d.max(d);
                            }
                        }
                    }
                    if max_d < -below || min_d > above {
                        continue;
                    }
                }
            }
            out.push(el.id);
        }
        out
    }

    /// Prepares the native Create Drawing inspector panel (`Bench::CreateDrawing`) from the
    /// active Model View (for GA drawings) or current 3D selection / assembly.
    pub(crate) fn start_create_drawing(&mut self, kind: DrawingKind) {
        self.drawing_workspace.mode = WorkspaceMode::Model3D;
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

        let active_view_id = self.views.active_view().map(|v| v.id);
        let active_view_plane = self
            .views
            .active_view()
            .map(Self::plane_for_model_view)
            .unwrap_or("top");
        let active_view_name = self
            .views
            .active_view()
            .map(|v| v.name.to_uppercase())
            .unwrap_or_else(|| format!("GA {}", self.drawing_workspace.list.len() + 1));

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
            DrawingKind::GeneralArrangement => (
                self.visible_elements_for_view(active_view_id),
                active_view_name,
                None,
            ),
        };

        self.drawing_workspace.create = CreateForm {
            kind,
            name: suggested_name,
            assembly_name,
            element_ids,
            source_view_id: active_view_id,
            plane: if kind == DrawingKind::GeneralArrangement {
                active_view_plane.to_owned()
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
            include_part_list: false,
            deduplicate_marks: true,
        };
        self.set_bench(super::workbench::Bench::CreateDrawing);
    }

    /// Native right-side Inspector panel for `Bench::CreateDrawing`.
    pub(crate) fn create_drawing_panel(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        ui.set_max_width(ui.available_width());
        let heading = match self.drawing_workspace.create.kind {
            DrawingKind::SinglePart => "New single-part drawing",
            DrawingKind::Assembly => "New assembly drawing",
            DrawingKind::GeneralArrangement => "New GA drawing",
        };
        kit::type_box(ui, Icon::Sheet, heading);

        let mut model_views: Vec<(beamcraft_model::id::Uuid7, String, &'static str, usize)> = self
            .views
            .book
            .views()
            .iter()
            .map(|v| {
                (
                    v.id,
                    v.name.clone(),
                    Self::plane_for_model_view(v),
                    v.overrides.len(),
                )
            })
            .collect();
        model_views.sort_by(|a, b| a.1.cmp(&b.1));

        let ga_view_id = self.drawing_workspace.create.source_view_id;
        let ga_visible_count =
            if self.drawing_workspace.create.kind == DrawingKind::GeneralArrangement {
                self.visible_elements_for_view(ga_view_id).len()
            } else {
                0
            };
        let mut open_filters = false;
        let mut open_view_props: Option<beamcraft_model::id::Uuid7> = None;

        let form = &mut self.drawing_workspace.create;
        let kind_short = |k: DrawingKind| match k {
            DrawingKind::SinglePart => "Single-part (W)",
            DrawingKind::Assembly => "Assembly (A)",
            DrawingKind::GeneralArrangement => "GA drawing",
        };
        kit::section(ui, "cr-drw", "Drawing", true, |ui| {
            kit::prop_row(ui, "Kind", |ui| {
                egui::ComboBox::from_id_salt("cr-drw-kind")
                    .width(ui.available_width())
                    .selected_text(kind_short(form.kind))
                    .show_ui(ui, |ui| {
                        for k in [
                            DrawingKind::SinglePart,
                            DrawingKind::Assembly,
                            DrawingKind::GeneralArrangement,
                        ] {
                            ui.selectable_value(&mut form.kind, k, kind_short(k));
                        }
                    });
            });
            match form.kind {
                DrawingKind::GeneralArrangement => {
                    let selected_label = form
                        .source_view_id
                        .and_then(|id| model_views.iter().find(|(vid, _, _, _)| *vid == id))
                        .map(|(_, name, _, _)| name.clone())
                        .unwrap_or_else(|| "Active 3D view".to_owned());
                    let active_filters = form
                        .source_view_id
                        .and_then(|id| model_views.iter().find(|(vid, _, _, _)| *vid == id))
                        .map_or(0, |(_, _, _, f)| *f);
                    kit::prop_row(ui, "Model view", |ui| {
                        egui::ComboBox::from_id_salt("cr-drw-model-view")
                            .width(ui.available_width())
                            .selected_text(selected_label)
                            .show_ui(ui, |ui| {
                                for (vid, vname, vplane, _) in &model_views {
                                    if ui
                                        .selectable_label(form.source_view_id == Some(*vid), vname)
                                        .clicked()
                                    {
                                        form.source_view_id = Some(*vid);
                                        form.plane = (*vplane).to_owned();
                                        form.name = vname.to_uppercase();
                                    }
                                }
                            });
                    });
                    let vis_info = if active_filters > 0 {
                        format!("{ga_visible_count} visible ({active_filters} filter(s))")
                    } else {
                        format!("{ga_visible_count} visible part(s)")
                    };
                    kit::prop_info(ui, "From view", Some(&vis_info), "—");
                    ui.horizontal(|ui| {
                        if ui
                            .small_button("View filters…")
                            .on_hover_text("Create or edit filters to control which parts appear in the model view")
                            .clicked()
                        {
                            open_filters = true;
                        }
                        if let Some(vid) = form.source_view_id
                            && ui
                                .small_button("View properties…")
                                .on_hover_text("Assign filters, depth and visibility to the model view")
                                .clicked()
                        {
                            open_view_props = Some(vid);
                        }
                    });
                }
                DrawingKind::SinglePart => {
                    let total = form.element_ids.len();
                    let info = if total == 0 {
                        "Select one or more parts in 3D".to_owned()
                    } else if total == 1 {
                        "1 selected part (1 drawing)".to_owned()
                    } else {
                        let unique = if form.deduplicate_marks {
                            let mut seen = std::collections::BTreeSet::new();
                            let mut count = 0usize;
                            for id in &form.element_ids {
                                if let Some(m) = self.grid_scene.part_marks.get(id) {
                                    if seen.insert(m.clone()) {
                                        count += 1;
                                    }
                                } else {
                                    count += 1;
                                }
                            }
                            count
                        } else {
                            total
                        };
                        format!("{total} selected → {unique} separate drawing(s)")
                    };
                    kit::prop_info(ui, "Parts", Some(&info), "—");
                    if total > 1 {
                        kit::prop_row(ui, "Batch", |ui| {
                            ui.checkbox(&mut form.deduplicate_marks, "One per unique mark");
                        });
                    }
                }
                DrawingKind::Assembly => {
                    let info = if let Some(asm) = &form.assembly_name {
                        format!("{asm} ({} parts)", form.element_ids.len())
                    } else if form.element_ids.is_empty() {
                        "Select an assembly in 3D".to_owned()
                    } else {
                        format!("{} selected part(s)", form.element_ids.len())
                    };
                    kit::prop_info(ui, "Assembly", Some(&info), "—");
                }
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
        if open_filters {
            let first = self.filter_choices().first().map(|f| f.name.clone());
            self.open_filter_editor(first);
        }
        if let Some(vid) = open_view_props {
            self.edit_view(vid);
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

        ui.set_max_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            kit::search_field(
                ui,
                &mut self.drawing_workspace.browser_search,
                "Search drawings",
                60.0,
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
        let ga_elements = if self.drawing_workspace.create.kind == DrawingKind::GeneralArrangement {
            let ids = self.visible_elements_for_view(self.drawing_workspace.create.source_view_id);
            if ids.is_empty() {
                self.drawing_workspace.note = Some(Err(
                    "No visible parts in the selected model view (check view filters or depth)."
                        .into(),
                ));
                return;
            }
            Some(ids)
        } else {
            None
        };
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
        // Single-part drawings (W) ALWAYS draw one part per drawing (never cram 9 parts onto 1 sheet!).
        if form.kind == DrawingKind::SinglePart && form.element_ids.len() > 1 {
            let mut seen_marks = std::collections::BTreeSet::new();
            let mut batch: Vec<CreateDrawingRequest> = Vec::new();
            for (idx, &part_id) in form.element_ids.iter().enumerate() {
                let mark = self.grid_scene.part_marks.get(&part_id).cloned();
                if form.deduplicate_marks
                    && let Some(ref m) = mark
                    && !seen_marks.insert(m.clone())
                {
                    continue;
                }
                let draw_name = match mark {
                    Some(m) if !m.is_empty() => format!("PART {m}"),
                    _ => format!("{} {}", form.name.trim(), idx + 1),
                };
                batch.push(CreateDrawingRequest {
                    store: self.source.store.clone(),
                    actor: self.source.actor.clone(),
                    name: draw_name,
                    kind: DrawingKind::SinglePart,
                    assembly_name: None,
                    element_ids: vec![part_id],
                    plane: form.plane.clone(),
                    sheet_size: form.sheet_size,
                    scale_denominator,
                    project: form.project.clone(),
                    author: form.author.clone(),
                    include_second_view: form.include_second_view,
                    include_part_list: form.include_part_list,
                });
            }
            let count = batch.len();
            let mut iter = batch.into_iter();
            let Some(first_req) = iter.next() else {
                self.drawing_workspace.note =
                    Some(Err("Select at least one steel part in 3D.".into()));
                return;
            };
            let rest: Vec<CreateDrawingRequest> = iter.collect();
            self.set_bench(super::workbench::Bench::Select);
            self.spawn_drawing_edit(move |worker, control| {
                let first_canvas = worker::create_drawing_at(worker, first_req, control)?;
                for req in rest {
                    let _ = worker::create_drawing_at(worker, req, control)?;
                }
                Ok(WorkspaceReply::Canvas(
                    Box::new(first_canvas),
                    Some(format!("Created {count} single-part drawing(s).")),
                ))
            });
            return;
        }

        let request = CreateDrawingRequest {
            store: self.source.store.clone(),
            actor: self.source.actor.clone(),
            name: form.name.clone(),
            kind: form.kind,
            assembly_name: form.assembly_name.clone(),
            element_ids: ga_elements.unwrap_or_else(|| form.element_ids.clone()),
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
        self.ribbon_tab = super::workbench::RibbonTab::Drawings;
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
                    self.ribbon_tab = super::workbench::RibbonTab::Drawings;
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
            let ([sheet_w, sheet_h], inset) = sheet_dims(&canvas);
            let x = (sheet_w - inset - table.total_width_mm() - 2.0).max(inset + 2.0);
            table.origin_mm = [((x * 10.0).round()) / 10.0, sheet_h - inset - 2.0];
            let mut extras = canvas.extras.clone();
            table.id = format!("tbl-{}", extras.tables.len() + 1);
            extras.tables.push(table);
            self.commit_extras(canvas.directory, extras, false, "Table inserted on sheet.");
        }
    }

    /// Drawing sheet tool groups rendered inside the permanent `Drawings` ribbon tab
    /// (Revit-style: ribbon tabs and groups stay identical in 3D and Drawings; sheet tools are
    /// enabled when a drawing is active and disabled in 3D).
    pub(crate) fn drawing_ribbon_groups(&mut self, ui: &mut Ui) {
        let palette = Palette::current(ui);
        let busy = self.drawing_workspace.busy() || !self.drawing_workspace.in_drawing();
        let active_sheet = self.drawing_workspace.in_drawing();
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
        let landscape = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.extras.landscape);
        let color_mode = self
            .drawing_workspace
            .canvas
            .as_ref()
            .map_or(DrawingColorMode::Color, |c| c.extras.color_mode);
        let show_grids = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.extras.default_view_settings.show_grids);
        let show_hidden = self.drawing_workspace.canvas.as_ref().is_some_and(|c| {
            c.extras.default_view_settings.lines.hidden_lines.visible
                || c.extras
                    .default_view_settings
                    .lines
                    .own_hidden_lines
                    .visible
        });
        let show_fillets = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.extras.default_view_settings.lines.show_fillet_lines);
        let show_frames = self
            .drawing_workspace
            .canvas
            .as_ref()
            .is_some_and(|c| c.extras.show_view_frames);
        let grid_dims = self.drawing_workspace.canvas.as_ref().is_some_and(|c| {
            c.extras
                .dimensions
                .iter()
                .any(|d| d.id.starts_with("auto-grid-"))
        });
        let overall_dims = self.drawing_workspace.canvas.as_ref().is_some_and(|c| {
            c.extras
                .dimensions
                .iter()
                .any(|d| d.id.starts_with("auto-overall-"))
        });
        let has_sel = self.drawing_workspace.selected.is_some();
        let tool = self.drawing_workspace.tool;
        let mut set_tool: Option<DrawTool> = None;

        let group = |ui: &mut Ui, name: &str, add: &mut dyn FnMut(&mut Ui)| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = vec2(3.0, 2.0);
                let row = ui.horizontal(|ui| add(ui));
                ui.allocate_ui_with_layout(
                    vec2(row.response.rect.width(), 11.0),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.label(RichText::new(name).size(9.5).color(palette.muted));
                    },
                );
            });
            ui.separator();
        };

        group(ui, "Sheet & Layout", &mut |ui| {
            if drw_tool_button(
                ui,
                Icon::Select,
                "Select",
                active_sheet && tool == DrawTool::Select,
                active_sheet,
            )
            .clicked()
            {
                set_tool = Some(DrawTool::Select);
            }
            if drw_tool_button(ui, Icon::Fit, "Fit (F)", false, active_sheet).clicked() {
                self.drawing_workspace.fit_next = true;
            }
            if drw_tool_button(
                ui,
                if landscape {
                    Icon::LandscapeSheet
                } else {
                    Icon::PortraitSheet
                },
                if landscape { "Landscape" } else { "Portrait" },
                landscape,
                !busy,
            )
            .on_hover_text("Toggle sheet orientation (Landscape / Portrait)")
            .clicked()
            {
                action = Some(EditorAction::ToggleLandscape(!landscape));
            }
            if drw_tool_button(ui, Icon::Arrange, "Arrange", false, !busy)
                .on_hover_text("Auto-arrange non-fixed views inside the free sheet area")
                .clicked()
            {
                action = Some(EditorAction::ArrangeViews);
            }
            if drw_tool_button(
                ui,
                Icon::ColorMode,
                color_mode.label(),
                color_mode != DrawingColorMode::Color,
                !busy,
            )
            .on_hover_text(
                "Cycle drawing colour mode: Color / Grayscale / Black & white (shortcut: B)",
            )
            .clicked()
            {
                action = Some(EditorAction::CycleColorMode);
            }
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
        });

        group(ui, "Views", &mut |ui| {
            if drw_tool_button(
                ui,
                Icon::NewView,
                "Add view",
                tool == DrawTool::AddView,
                !busy,
            )
            .on_hover_text("Place a filtered 3D Model View or orthographic projection on the sheet")
            .clicked()
            {
                set_tool = Some(DrawTool::AddView);
            }
            if drw_tool_button(
                ui,
                Icon::SectionCut,
                "Section",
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
                Icon::DetailCallout,
                "Detail",
                tool == DrawTool::AddDetail,
                !busy,
            )
            .on_hover_text("Draw a detail circle on a view and place a magnified detail")
            .clicked()
            {
                set_tool = Some(DrawTool::AddDetail);
            }
            if drw_tool_button(ui, Icon::Grid, "Grids", show_grids, !busy)
                .on_hover_text("Toggle structural grid axes and bubbles in drawing views")
                .clicked()
            {
                action = Some(EditorAction::ToggleDefaultGrids(!show_grids));
            }
            if drw_tool_button(ui, Icon::HiddenLines, "Hidden", show_hidden, !busy)
                .on_hover_text("Toggle hidden and own-hidden lines inside steel parts")
                .clicked()
            {
                action = Some(EditorAction::ToggleDefaultHiddenLines(!show_hidden));
            }
            if drw_tool_button(ui, Icon::FilletLines, "Fillets", show_fillets, !busy)
                .on_hover_text(
                    "Show or hide fillet radius / inner-contour lines (радиусы скругления)",
                )
                .clicked()
            {
                action = Some(EditorAction::ToggleDefaultFilletLines(!show_fillets));
            }
            if drw_tool_button(ui, Icon::ViewFrame, "Frames", show_frames, !busy)
                .on_hover_text("Toggle view boundary frames on screen")
                .clicked()
            {
                action = Some(EditorAction::ToggleViewFrames(!show_frames));
            }
        });

        group(ui, "Dimensions", &mut |ui| {
            if drw_tool_button(
                ui,
                Icon::DimAligned,
                "Aligned",
                tool == DrawTool::DimAligned,
                !busy,
            )
            .on_hover_text(
                "Smart chain dimension (shortcut: D). Click 2+ snapped references, then click empty space / Enter to place. Space cycles H / V / Aligned.",
            )
            .clicked()
            {
                set_tool = Some(DrawTool::DimAligned);
            }
            if drw_tool_button(
                ui,
                Icon::DimHorizontal,
                "Horiz.",
                tool == DrawTool::DimHorizontal,
                !busy,
            )
            .on_hover_text("Horizontal chain dimension (snaps to End, Mid, Center, Grid, Edge)")
            .clicked()
            {
                set_tool = Some(DrawTool::DimHorizontal);
            }
            if drw_tool_button(
                ui,
                Icon::DimVertical,
                "Vert.",
                tool == DrawTool::DimVertical,
                !busy,
            )
            .on_hover_text("Vertical chain dimension (snaps to End, Mid, Center, Grid, Edge)")
            .clicked()
            {
                set_tool = Some(DrawTool::DimVertical);
            }
            if drw_tool_button(
                ui,
                Icon::DimAngular,
                "Angular",
                tool == DrawTool::DimAngular,
                !busy,
            )
            .on_hover_text("Angular dimension in degrees (pick vertex, ray 1, ray 2, arc radius)")
            .clicked()
            {
                set_tool = Some(DrawTool::DimAngular);
            }
            if drw_tool_button(
                ui,
                Icon::DimRadial,
                "Ø / R",
                tool == DrawTool::DimRadial,
                !busy,
            )
            .on_hover_text("Diameter (Ø) or Radial (R) dimension (Space toggles Ø / R)")
            .clicked()
            {
                set_tool = Some(DrawTool::DimRadial);
            }
            if drw_tool_button(ui, Icon::DimGrid, "Grid dims", grid_dims, !busy)
                .on_hover_text("Toggle automatic grid-to-grid dimension chains")
                .clicked()
            {
                action = Some(EditorAction::ToggleDefaultGridDims(!grid_dims));
            }
            if drw_tool_button(ui, Icon::DimOverall, "Overall", overall_dims, !busy)
                .on_hover_text("Toggle automatic overall horizontal & vertical dimensions")
                .clicked()
            {
                action = Some(EditorAction::ToggleDefaultOverallDims(!overall_dims));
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
            if drw_tool_button(ui, Icon::AutoMarks, "Add marks", false, !busy)
                .on_hover_text("Create editable leader marks for all parts in the active view")
                .clicked()
            {
                action = Some(EditorAction::AddAllMarks(None));
            }
            if drw_tool_button(ui, Icon::Numbering, "Auto marks", auto_marks, !busy).clicked() {
                action = Some(EditorAction::ToggleAutoMarks(!auto_marks));
            }
        });

        group(ui, "Tables", &mut |ui| {
            if drw_tool_button(ui, Icon::Table, "Part list", false, !busy)
                .on_hover_text("Insert a Part List table on the sheet")
                .clicked()
            {
                self.drawing_workspace.table_source = DrawingTableSource::PartList;
                action = Some(EditorAction::PlaceTableTopRight);
            }
            if drw_tool_button(ui, Icon::BomTable, "Material BOM", false, !busy)
                .on_hover_text("Insert a Material Summary (BOM) table on the sheet")
                .clicked()
            {
                self.drawing_workspace.table_source = DrawingTableSource::MaterialSummary;
                action = Some(EditorAction::PlaceTableTopRight);
            }
            if drw_tool_button(ui, Icon::Assembly, "Assemblies", false, !busy)
                .on_hover_text("Insert an Assembly List table on the sheet")
                .clicked()
            {
                self.drawing_workspace.table_source = DrawingTableSource::AssemblyList;
                action = Some(EditorAction::PlaceTableTopRight);
            }
            if drw_tool_button(
                ui,
                Icon::PlaceTable,
                "Place table",
                tool == DrawTool::InsertTable,
                !busy,
            )
            .on_hover_text(
                "Choose a table or custom schedule in the right inspector and click to place",
            )
            .clicked()
            {
                set_tool = Some(DrawTool::InsertTable);
            }
        });

        group(ui, "Drafting", &mut |ui| {
            for (t, icon, lbl) in [
                (DrawTool::DraftLine, Icon::Beam, "Line"),
                (DrawTool::DraftRect, Icon::Plate, "Rect"),
                (DrawTool::DraftCircle, Icon::Hole, "Circle"),
                (DrawTool::DraftText, Icon::Callout, "Text"),
            ] {
                if drw_tool_button(ui, icon, lbl, tool == t, !busy).clicked() {
                    set_tool = Some(t);
                }
            }
            if drw_tool_button(ui, Icon::Delete, "Delete", false, has_sel && !busy).clicked() {
                action = Some(EditorAction::DeleteSelected);
            }
        });

        group(ui, "Output", &mut |ui| {
            if drw_tool_button(ui, Icon::Shared, "Publish", false, !busy)
                .on_hover_text("Publish an immutable document version")
                .clicked()
            {
                action = Some(EditorAction::Publish);
            }
            if drw_tool_button(ui, Icon::Sheet, "Export PDF", false, !busy).clicked() {
                action = Some(EditorAction::Export(Format::Pdf));
            }
            if drw_tool_button(ui, Icon::Sheet, "Export SVG", false, !busy).clicked() {
                action = Some(EditorAction::Export(Format::Svg));
            }
        });

        if let Some(next_tool) = set_tool {
            self.drawing_workspace.tool = next_tool;
            self.drawing_workspace.step = ToolStep::Idle;
        }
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
                if !matches!(self.drawing_workspace.step, ToolStep::Idle) {
                    self.drawing_workspace.step = ToolStep::Idle;
                } else if self.drawing_workspace.tool != DrawTool::Select {
                    self.drawing_workspace.tool = DrawTool::Select;
                    self.drawing_workspace.step = ToolStep::Idle;
                } else {
                    self.drawing_workspace.selected = None;
                }
            }
            // BIMCraft-style `D` shortcut activates smart Aligned / Chain dimensioning.
            if ui.input(|i| i.key_pressed(egui::Key::D) && !i.modifiers.ctrl && !i.modifiers.alt)
                && !self.drawing_workspace.busy()
            {
                self.drawing_workspace.tool = DrawTool::DimAligned;
                self.drawing_workspace.step = ToolStep::Idle;
            }
            if ui.input(|i| i.key_pressed(egui::Key::F)) {
                self.drawing_workspace.fit_next = true;
            }
            if ui.input(|i| i.key_pressed(egui::Key::B)) && !self.drawing_workspace.busy() {
                action = Some(EditorAction::CycleColorMode);
            }
            // Space / Tab cycles orientation while placing a dimension chain or toggles Ø / R.
            if ui.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Tab)) {
                match &mut self.drawing_workspace.step {
                    ToolStep::DimChain { forced_orient, .. } => {
                        *forced_orient = match *forced_orient {
                            None => Some(DimOrientation::Horizontal),
                            Some(DimOrientation::Horizontal) => Some(DimOrientation::Vertical),
                            Some(DimOrientation::Vertical) => Some(DimOrientation::Aligned),
                            _ => None,
                        };
                    }
                    ToolStep::DimRadial { is_diameter, .. } => {
                        *is_diameter = !*is_diameter;
                    }
                    _ => {}
                }
            }
            // Backspace pops the last reference point when building a dimension chain.
            let popped_chain = if ui.input(|i| i.key_pressed(egui::Key::Backspace)) {
                if let ToolStep::DimChain { points, .. } = &mut self.drawing_workspace.step {
                    points.pop();
                    if points.is_empty() {
                        self.drawing_workspace.step = ToolStep::Idle;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !popped_chain
                && ui.input(|i| {
                    i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)
                })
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
        let model_views_snapshot: Vec<(beamcraft_model::id::Uuid7, String, &'static str, usize)> =
            if ws.tool == DrawTool::AddView {
                let mut list: Vec<_> = self
                    .views
                    .book
                    .views()
                    .iter()
                    .map(|v| {
                        (
                            v.id,
                            v.name.clone(),
                            Self::plane_for_model_view(v),
                            v.overrides.len(),
                        )
                    })
                    .collect();
                list.sort_by(|a, b| a.1.cmp(&b.1));
                list
            } else {
                Vec::new()
            };
        let add_view_visible_count = if ws.tool == DrawTool::AddView {
            ws.new_view_model_view
                .map(|vid| self.visible_elements_for_view(Some(vid)).len())
        } else {
            None
        };
        let ws = &mut self.drawing_workspace;
        match ws.tool {
            DrawTool::AddView => {
                kit::type_box(ui, Icon::NewView, "Add view to sheet");
                if ui.small_button("← Back to Select").clicked() {
                    ws.tool = DrawTool::Select;
                    ws.step = ToolStep::Idle;
                    return;
                }
                ui.add_space(4.0);
                kit::section(ui, "d-tool", "View source & settings", true, |ui| {
                    let from_model = ws.new_view_model_view.is_some();
                    kit::prop_row(ui, "Source", |ui| {
                        ui.horizontal(|ui| {
                            if ui.selectable_label(from_model, "3D Model view").clicked()
                                && ws.new_view_model_view.is_none()
                                && let Some((vid, vname, vplane, _)) = model_views_snapshot.first()
                            {
                                ws.new_view_model_view = Some(*vid);
                                ws.new_view_plane = (*vplane).to_owned();
                                ws.new_view_title = vname.to_uppercase();
                            }
                            if ui.selectable_label(!from_model, "Orthographic").clicked() {
                                ws.new_view_model_view = None;
                            }
                        });
                    });
                    if let Some(sel_vid) = ws.new_view_model_view {
                        let sel_name = model_views_snapshot
                            .iter()
                            .find(|(vid, _, _, _)| *vid == sel_vid)
                            .map(|(_, n, _, _)| n.clone())
                            .unwrap_or_else(|| "Select model view".into());
                        kit::prop_row(ui, "Model view", |ui| {
                            egui::ComboBox::from_id_salt("add-view-mv")
                                .width(ui.available_width())
                                .selected_text(sel_name)
                                .show_ui(ui, |ui| {
                                    for (vid, vname, vplane, _) in &model_views_snapshot {
                                        if ui
                                            .selectable_label(
                                                ws.new_view_model_view == Some(*vid),
                                                vname,
                                            )
                                            .clicked()
                                        {
                                            ws.new_view_model_view = Some(*vid);
                                            ws.new_view_plane = (*vplane).to_owned();
                                            ws.new_view_title = vname.to_uppercase();
                                        }
                                    }
                                });
                        });
                        if let Some(cnt) = add_view_visible_count {
                            let info = format!("{cnt} visible part(s) (with view filters)");
                            kit::prop_info(ui, "Parts", Some(&info), "—");
                        }
                    }
                    kit::prop_row(ui, "Projection", |ui| {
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
                                        && ws.new_view_model_view.is_none()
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
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Click anywhere on the sheet to place, or click below:")
                            .size(11.0)
                            .color(palette.muted),
                    );
                    ui.add_space(4.0);
                    if theme::button(ui, Kind::Primary, "Place on sheet", !busy).clicked() {
                        let ([sw, sh], inset) = sheet_dims(canvas);
                        let offset = (canvas.views.len() as f64) * 18.0;
                        let origin = [
                            (inset + sw * 0.45 + offset).min(sw - inset - 40.0),
                            (sh * 0.55 - offset * 0.5).max(inset + TITLE_BLOCK_HEIGHT_MM + 30.0),
                        ];
                        *action = Some(EditorAction::AddView {
                            plane: ws.new_view_plane.clone(),
                            scale: ws.new_view_scale,
                            origin: [
                                (origin[0] * 10.0).round() / 10.0,
                                (origin[1] * 10.0).round() / 10.0,
                            ],
                            title: ws.new_view_title.clone(),
                            model_view_id: ws.new_view_model_view,
                        });
                        ws.tool = DrawTool::Select;
                    }
                });
                return;
            }
            DrawTool::AddSection => {
                kit::type_box(ui, Icon::CutPlane, "Section view");
                if ui.small_button("← Back to Select").clicked() {
                    ws.tool = DrawTool::Select;
                    ws.step = ToolStep::Idle;
                    return;
                }
                ui.add_space(4.0);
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
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(ws.tool.prompt(&ws.step))
                            .size(11.0)
                            .color(palette.muted),
                    );
                });
                return;
            }
            DrawTool::AddDetail => {
                kit::type_box(ui, Icon::Search, "Detail view");
                if ui.small_button("← Back to Select").clicked() {
                    ws.tool = DrawTool::Select;
                    ws.step = ToolStep::Idle;
                    return;
                }
                ui.add_space(4.0);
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
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(ws.tool.prompt(&ws.step))
                            .size(11.0)
                            .color(palette.muted),
                    );
                });
                return;
            }
            DrawTool::DimHorizontal
            | DrawTool::DimVertical
            | DrawTool::DimAligned
            | DrawTool::DimAngular
            | DrawTool::DimRadial => {
                let (ic, title) = match ws.tool {
                    DrawTool::DimHorizontal => (Icon::DimHorizontal, "Horizontal dimension"),
                    DrawTool::DimVertical => (Icon::DimVertical, "Vertical dimension"),
                    DrawTool::DimAngular => (Icon::DimAngular, "Angular dimension"),
                    DrawTool::DimRadial => (Icon::DimRadial, "Diameter / Radial dimension"),
                    _ => (Icon::DimAligned, "Smart chain dimension (D)"),
                };
                kit::type_box(ui, ic, title);
                kit::section(ui, "d-dim", "Format & style", true, |ui| {
                    kit::prop_row(ui, "Arrows", |ui| {
                        egui::ComboBox::from_id_salt("tool-dim-arrow")
                            .width(ui.available_width())
                            .selected_text(ws.dim_arrow.label())
                            .show_ui(ui, |ui| {
                                for st in [
                                    DimArrowStyle::Tick,
                                    DimArrowStyle::FilledArrow,
                                    DimArrowStyle::Dot,
                                ] {
                                    ui.selectable_value(&mut ws.dim_arrow, st, st.label());
                                }
                            });
                    });
                    kit::prop_row(ui, "Units", |ui| {
                        ui.horizontal(|ui| {
                            for u in [DimUnits::Millimetres, DimUnits::Metres] {
                                ui.selectable_value(&mut ws.dim_units, u, u.label());
                            }
                        });
                    });
                    kit::prop_row(ui, "Decimals", |ui| {
                        ui.horizontal(|ui| {
                            for d in 0..=3u8 {
                                ui.selectable_value(&mut ws.dim_decimals, d, d.to_string());
                            }
                        });
                    });
                    super::field(ui, "Prefix", &mut ws.dim_prefix);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(ws.tool.prompt(&ws.step))
                            .size(11.0)
                            .color(palette.muted),
                    );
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
                        egui::ComboBox::from_id_salt("tool-mark-frame")
                            .width(ui.available_width())
                            .selected_text(ws.mark_frame.label())
                            .show_ui(ui, |ui| {
                                for frame in [
                                    MarkFrame::Underline,
                                    MarkFrame::Box,
                                    MarkFrame::Circle,
                                    MarkFrame::None,
                                ] {
                                    ui.selectable_value(&mut ws.mark_frame, frame, frame.label());
                                }
                            });
                    });
                    kit::prop_row(ui, "Leader", |ui| {
                        egui::ComboBox::from_id_salt("tool-mark-leader")
                            .width(ui.available_width())
                            .selected_text(ws.mark_leader.label())
                            .show_ui(ui, |ui| {
                                for lm in
                                    [LeaderMode::Always, LeaderMode::None, LeaderMode::InsidePart]
                                {
                                    ui.selectable_value(&mut ws.mark_leader, lm, lm.label());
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

        // Level 2 & 3: Selected object inspector (View / Table / Dimension / Mark).
        match ws.selected.clone() {
            Some(SheetSelection::View(view_id)) => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    if ws.view_edit_id != Some(view_id) {
                        ws.view_edit_id = Some(view_id);
                        ws.view_edit_title = view.title.clone().unwrap_or_default();
                        ws.view_edit_plane = view.plane.clone().unwrap_or_else(|| "top".into());
                        ws.view_edit_scale = format!("{}", view.scale_denominator);
                        ws.view_edit_ox = format!("{:.1}", view.origin[0]);
                        ws.view_edit_oy = format!("{:.1}", view.origin[1]);
                        ws.view_edit_cut_mm =
                            view.cut_mm.map_or_else(String::new, |c| format!("{c:.0}"));
                        ws.view_edit_cut_side =
                            view.cut_side.clone().unwrap_or_else(|| "positive".into());
                        let cfg = canvas.extras.settings_for_view(view_id);
                        ws.view_edit_depth_fwd = cfg
                            .section_depth_forward_mm
                            .map_or_else(String::new, |d| format!("{d:.0}"));
                        ws.view_edit_depth_bwd = format!("{:.0}", cfg.section_depth_behind_mm);
                        ws.view_edit_cfg = cfg;
                    }
                    let kind_label = match view.kind {
                        CanvasViewKind::Primary => "Primary view (Level 2)",
                        CanvasViewKind::Placed => "Projected view (Level 2)",
                        CanvasViewKind::Section => "Section view (Level 2)",
                        CanvasViewKind::Detail => "Detail view (Level 2)",
                    };
                    kit::type_box(ui, Icon::ViewFrame, kind_label);
                    if ui.small_button("← Drawing properties").clicked() {
                        ws.selected = None;
                        return;
                    }
                    ui.add_space(4.0);

                    kit::section(ui, "v-attr", "Attributes", true, |ui| {
                        super::field(ui, "Title", &mut ws.view_edit_title);
                        edit_view_label_fields(ui, &mut ws.view_edit_cfg);
                        if matches!(view.kind, CanvasViewKind::Primary | CanvasViewKind::Placed) {
                            kit::prop_row(ui, "Projection", |ui| {
                                egui::ComboBox::from_id_salt("v-edit-plane")
                                    .width(ui.available_width())
                                    .selected_text(ws.view_edit_plane.as_str())
                                    .show_ui(ui, |ui| {
                                        for (tok, lbl) in [
                                            ("front", "Front"),
                                            ("top", "Top / Plan"),
                                            ("right", "Side"),
                                        ] {
                                            ui.selectable_value(
                                                &mut ws.view_edit_plane,
                                                tok.to_owned(),
                                                lbl,
                                            );
                                        }
                                    });
                            });
                        }
                        kit::prop_row(ui, "Scale 1:", |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut ws.view_edit_scale)
                                        .desired_width(54.0),
                                );
                                egui::ComboBox::from_id_salt("v-edit-scale-pre")
                                    .width(64.0)
                                    .selected_text("Preset")
                                    .show_ui(ui, |ui| {
                                        for &s in SCALES {
                                            if ui
                                                .selectable_label(false, format!("1:{s}"))
                                                .clicked()
                                            {
                                                ws.view_edit_scale = format!("{s}");
                                            }
                                        }
                                    });
                            });
                        });
                        kit::prop_row(ui, "Placement", |ui| {
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut ws.view_edit_cfg.place_fixed,
                                    false,
                                    "Free",
                                );
                                ui.selectable_value(
                                    &mut ws.view_edit_cfg.place_fixed,
                                    true,
                                    "Fixed",
                                );
                            });
                        });
                        kit::prop_row(ui, "Origin, mm", |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut ws.view_edit_ox)
                                        .desired_width(52.0),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut ws.view_edit_oy)
                                        .desired_width(52.0),
                                );
                            });
                        });
                        if view.kind == CanvasViewKind::Section {
                            super::field(ui, "Cut plane, mm", &mut ws.view_edit_cut_mm);
                            kit::prop_row(ui, "Direction", |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut ws.view_edit_cut_side,
                                        "positive".to_owned(),
                                        "Positive (+)",
                                    );
                                    ui.selectable_value(
                                        &mut ws.view_edit_cut_side,
                                        "negative".to_owned(),
                                        "Negative (−)",
                                    );
                                });
                            });
                            super::field(ui, "Depth fwd, mm", &mut ws.view_edit_depth_fwd);
                            super::field(ui, "Depth bwd, mm", &mut ws.view_edit_depth_bwd);
                        }
                    });

                    kit::section(ui, "v-disp", "Display & Grids", true, |ui| {
                        edit_view_display_fields(ui, "v-ed", &mut ws.view_edit_cfg);
                    });

                    kit::section(ui, "v-dims", "Auto dimensions", true, |ui| {
                        edit_auto_dim_fields(ui, "v-ed", &mut ws.view_edit_cfg);
                    });

                    kit::section(ui, "v-mrks", "Part marks", true, |ui| {
                        edit_auto_mark_fields(ui, "v-ed", &mut ws.view_edit_cfg);
                    });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if theme::button(ui, Kind::Primary, "Apply view", !busy).clicked() {
                            *action = Some(EditorAction::ApplyViewSettings(view_id));
                        }
                        if theme::button(ui, Kind::Secondary, "+ Mark all", !busy).clicked() {
                            *action = Some(EditorAction::AddAllMarks(Some(view_id)));
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("Reset defaults").small())
                            .clicked()
                        {
                            *action = Some(EditorAction::ResetViewDefaults(view_id));
                        }
                        if view.kind != CanvasViewKind::Primary
                            && theme::button(ui, Kind::Secondary, "Delete view", !busy).clicked()
                        {
                            *action = Some(EditorAction::DeleteView(view_id));
                        }
                    });
                    return;
                }
            }
            Some(SheetSelection::Table(ref table_id)) => {
                if let Some(table) = canvas.extras.tables.iter().find(|t| t.id == *table_id) {
                    if ws.table_edit_id.as_deref() != Some(table_id.as_str()) {
                        ws.table_edit_id = Some(table_id.clone());
                        ws.table_edit_title = table.title.clone();
                        ws.table_edit_scope = table.scope;
                        ws.table_edit_text_h = format!("{:.1}", table.text_height_mm);
                        ws.table_edit_row_h = format!("{:.1}", table.row_height_mm);
                        ws.table_edit_show_title = table.show_title;
                    }
                    kit::type_box(ui, Icon::Table, "Drawing table (Level 3)");
                    if ui.small_button("← Drawing properties").clicked() {
                        ws.selected = None;
                        return;
                    }
                    ui.add_space(4.0);
                    kit::section(ui, "t-prop", "Properties", true, |ui| {
                        super::field(ui, "Title", &mut ws.table_edit_title);
                        let dims = format!(
                            "{:.0} × {:.0} mm ({} rows)",
                            table.total_width_mm(),
                            table.total_height_mm(),
                            table.rows.len()
                        );
                        kit::prop_info(ui, "Size", Some(&dims), "—");
                        if table.source != DrawingTableSource::Custom {
                            kit::prop_row(ui, "Scope", |ui| {
                                ui.horizontal(|ui| {
                                    ui.selectable_value(
                                        &mut ws.table_edit_scope,
                                        DrawingTableScope::DrawingElements,
                                        "Drawing parts",
                                    );
                                    ui.selectable_value(
                                        &mut ws.table_edit_scope,
                                        DrawingTableScope::WholeModel,
                                        "Whole model",
                                    );
                                });
                            });
                        }
                        super::field(ui, "Text, mm", &mut ws.table_edit_text_h);
                        super::field(ui, "Row, mm", &mut ws.table_edit_row_h);
                        kit::prop_row(ui, "Header", |ui| {
                            ui.checkbox(&mut ws.table_edit_show_title, "Show title bar");
                        });
                        kit::prop_row(ui, "Align", |ui| {
                            ui.horizontal_wrapped(|ui| {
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
                                if ui.small_button("Top-left").clicked() {
                                    *action = Some(EditorAction::AlignTable(
                                        table_id.clone(),
                                        TableAnchor::TopLeft,
                                    ));
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if theme::button(ui, Kind::Primary, "Apply", !busy).clicked() {
                            *action = Some(EditorAction::ApplyTableProps(table_id.clone()));
                        }
                        if theme::button(ui, Kind::Secondary, "Refresh", !busy).clicked() {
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
                    if ws.dim_edit_id.as_deref() != Some(dim_id.as_str()) {
                        ws.dim_edit_id = Some(dim_id.clone());
                        ws.dim_edit_orient = dim.orientation;
                        ws.dim_edit_arrow = dim.arrow_style;
                        ws.dim_edit_units = dim.units;
                        ws.dim_edit_decimals = dim.decimal_places;
                        ws.dim_edit_text_h = format!("{:.1}", dim.text_height_mm);
                        ws.dim_edit_placement = dim.text_placement;
                        ws.dim_edit_show_val = dim.show_value;
                        ws.dim_edit_prefix = dim.prefix.clone();
                        ws.dim_edit_suffix = dim.suffix.clone();
                        ws.dim_edit_override = dim.override_text.clone();
                        ws.dim_edit_offset = format!("{:.1}", dim.offset_mm);
                        ws.dim_edit_fixed = dim.fixed;
                    }
                    kit::type_box(ui, Icon::DimAligned, "Dimension (Level 3)");
                    if ui.small_button("← Drawing properties").clicked() {
                        ws.selected = None;
                        return;
                    }
                    ui.add_space(4.0);
                    kit::section(ui, "dim-prop", "Appearance & Units", true, |ui| {
                        kit::prop_row(ui, "Type", |ui| {
                            let choices: &[DimOrientation] = match dim.orientation {
                                DimOrientation::Angular => &[DimOrientation::Angular],
                                DimOrientation::Radial | DimOrientation::Diameter => {
                                    &[DimOrientation::Diameter, DimOrientation::Radial]
                                }
                                _ => &[
                                    DimOrientation::Horizontal,
                                    DimOrientation::Vertical,
                                    DimOrientation::Aligned,
                                ],
                            };
                            egui::ComboBox::from_id_salt("dim-ed-orient")
                                .width(ui.available_width())
                                .selected_text(ws.dim_edit_orient.label())
                                .show_ui(ui, |ui| {
                                    for &o in choices {
                                        ui.selectable_value(&mut ws.dim_edit_orient, o, o.label());
                                    }
                                });
                        });
                        kit::prop_row(ui, "Arrows", |ui| {
                            egui::ComboBox::from_id_salt("dim-ed-arrow")
                                .width(ui.available_width())
                                .selected_text(ws.dim_edit_arrow.label())
                                .show_ui(ui, |ui| {
                                    for st in [
                                        DimArrowStyle::Tick,
                                        DimArrowStyle::FilledArrow,
                                        DimArrowStyle::Dot,
                                    ] {
                                        ui.selectable_value(&mut ws.dim_edit_arrow, st, st.label());
                                    }
                                });
                        });
                        kit::prop_row(ui, "Units", |ui| {
                            ui.horizontal(|ui| {
                                for u in [DimUnits::Millimetres, DimUnits::Metres] {
                                    ui.selectable_value(&mut ws.dim_edit_units, u, u.label());
                                }
                            });
                        });
                        kit::prop_row(ui, "Decimals", |ui| {
                            ui.horizontal(|ui| {
                                for d in 0..=3u8 {
                                    ui.selectable_value(
                                        &mut ws.dim_edit_decimals,
                                        d,
                                        d.to_string(),
                                    );
                                }
                            });
                        });
                        super::field(ui, "Text, mm", &mut ws.dim_edit_text_h);
                        kit::prop_row(ui, "Placement", |ui| {
                            ui.horizontal(|ui| {
                                for p in [DimTextPlacement::Above, DimTextPlacement::Centered] {
                                    ui.selectable_value(&mut ws.dim_edit_placement, p, p.label());
                                }
                            });
                        });
                        super::field(ui, "Offset, mm", &mut ws.dim_edit_offset);
                    });
                    kit::section(ui, "dim-txt", "Content & Tags", true, |ui| {
                        kit::prop_row(ui, "Value", |ui| {
                            ui.checkbox(&mut ws.dim_edit_show_val, "Show numeric value");
                        });
                        super::field(ui, "Prefix", &mut ws.dim_edit_prefix);
                        super::field(ui, "Suffix", &mut ws.dim_edit_suffix);
                        super::field(ui, "Override", &mut ws.dim_edit_override);
                        kit::prop_row(ui, "Lock", |ui| {
                            ui.checkbox(&mut ws.dim_edit_fixed, "Fixed placement");
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if theme::button(ui, Kind::Primary, "Apply", !busy).clicked() {
                            *action = Some(EditorAction::ApplyDimensionProps(dim_id.clone()));
                        }
                        if theme::button(ui, Kind::Secondary, "Delete", !busy).clicked() {
                            *action = Some(EditorAction::DeleteDimension(dim_id.clone()));
                        }
                    });
                    return;
                }
            }
            Some(SheetSelection::Mark(ref mark_id)) => {
                if let Some(mark) = canvas.extras.marks.iter().find(|m| m.id == *mark_id) {
                    if ws.mark_edit_id.as_deref() != Some(mark_id.as_str()) {
                        ws.mark_edit_id = Some(mark_id.clone());
                        ws.mark_edit_text = mark.text.clone();
                        ws.mark_edit_frame = mark.frame;
                        ws.mark_edit_leader = mark.leader;
                        ws.mark_edit_text_h = format!("{:.1}", mark.text_height_mm);
                        ws.mark_edit_opaque = mark.background_opaque;
                    }
                    let linked_part = mark
                        .element_id
                        .and_then(|eid| canvas.parts.iter().find(|p| p.id == eid));
                    kit::type_box(ui, Icon::Callout, "Part mark (Level 3)");
                    if ui.small_button("← Drawing properties").clicked() {
                        ws.selected = None;
                        return;
                    }
                    ui.add_space(4.0);
                    kit::section(ui, "mrk-prop", "Content & Style", true, |ui| {
                        super::field(ui, "Text", &mut ws.mark_edit_text);
                        if let Some(part) = linked_part {
                            kit::prop_row(ui, "Insert", |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    for (lbl, elem) in [
                                        ("+Pos", MarkElement::Position),
                                        ("+Profile", MarkElement::Profile),
                                        ("+Mat", MarkElement::Material),
                                        ("+Len", MarkElement::Length),
                                        ("+Name", MarkElement::Name),
                                    ] {
                                        if ui.small_button(lbl).clicked() {
                                            let tok = format_part_mark_elements(part, &[elem]);
                                            if !tok.is_empty() {
                                                if !ws.mark_edit_text.is_empty() {
                                                    ws.mark_edit_text.push_str(" - ");
                                                }
                                                ws.mark_edit_text.push_str(&tok);
                                            }
                                        }
                                    }
                                });
                            });
                        }
                        kit::prop_row(ui, "Frame", |ui| {
                            egui::ComboBox::from_id_salt("mrk-ed-frame")
                                .width(ui.available_width())
                                .selected_text(ws.mark_edit_frame.label())
                                .show_ui(ui, |ui| {
                                    for frame in [
                                        MarkFrame::Underline,
                                        MarkFrame::Box,
                                        MarkFrame::Circle,
                                        MarkFrame::None,
                                    ] {
                                        ui.selectable_value(
                                            &mut ws.mark_edit_frame,
                                            frame,
                                            frame.label(),
                                        );
                                    }
                                });
                        });
                        kit::prop_row(ui, "Leader", |ui| {
                            egui::ComboBox::from_id_salt("mrk-ed-leader")
                                .width(ui.available_width())
                                .selected_text(ws.mark_edit_leader.label())
                                .show_ui(ui, |ui| {
                                    for lm in [
                                        LeaderMode::Always,
                                        LeaderMode::None,
                                        LeaderMode::InsidePart,
                                    ] {
                                        ui.selectable_value(
                                            &mut ws.mark_edit_leader,
                                            lm,
                                            lm.label(),
                                        );
                                    }
                                });
                        });
                        super::field(ui, "Text, mm", &mut ws.mark_edit_text_h);
                        kit::prop_row(ui, "Mask", |ui| {
                            ui.checkbox(&mut ws.mark_edit_opaque, "Opaque background");
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if theme::button(ui, Kind::Primary, "Apply", !busy).clicked() {
                            *action = Some(EditorAction::ApplyMarkProps(mark_id.clone()));
                        }
                        if theme::button(ui, Kind::Secondary, "Delete", !busy).clicked() {
                            *action = Some(EditorAction::DeleteMark(mark_id.clone()));
                        }
                    });
                    return;
                }
            }
            None => {}
        }

        // Level 1: Drawing & Sheet properties (Tekla 3-level hierarchy).
        let heading = format!("{} drawing (Level 1)", canvas.extras.kind.label());
        kit::type_box(ui, Icon::Sheet, &heading);

        // Views Manager right inside Level 1 so adding/selecting/editing views, sections
        // and details is always 1 click away.
        let views_hdr = format!("Views on sheet ({})", canvas.views.len());
        kit::section(ui, "drw-views", &views_hdr, true, |ui| {
            for view in &canvas.views {
                let badge = match view.kind {
                    CanvasViewKind::Primary => "Base",
                    CanvasViewKind::Placed => "View",
                    CanvasViewKind::Section => "Sec",
                    CanvasViewKind::Detail => "Det",
                };
                let title = view.title.as_deref().unwrap_or("Untitled");
                let cfg = canvas.extras.settings_for_view(view.id);
                let fix = if cfg.place_fixed { " · Fixed" } else { "" };
                let row_lbl = format!("[{badge}] {title}  (1:{}{fix})", view.scale_denominator);
                if ui.selectable_label(false, row_lbl).clicked() {
                    ws.selected = Some(SheetSelection::View(view.id));
                }
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("+ Model view").small())
                    .on_hover_text("Place any filtered 3D Model View onto this sheet")
                    .clicked()
                {
                    if ws.new_view_model_view.is_none()
                        && let Some(first) = self
                            .views
                            .active_view()
                            .or_else(|| self.views.book.views().first())
                    {
                        ws.new_view_model_view = Some(first.id);
                        ws.new_view_plane = Self::plane_for_model_view(first).to_owned();
                        ws.new_view_title = first.name.to_uppercase();
                    }
                    ws.tool = DrawTool::AddView;
                    ws.step = ToolStep::Idle;
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("+ Ortho").small())
                    .on_hover_text("Place an orthographic projection (Front / Top / Side)")
                    .clicked()
                {
                    ws.new_view_model_view = None;
                    ws.tool = DrawTool::AddView;
                    ws.step = ToolStep::Idle;
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("+ Section").small())
                    .on_hover_text("Draw a cut line across a view and place a section view")
                    .clicked()
                {
                    ws.tool = DrawTool::AddSection;
                    ws.step = ToolStep::Idle;
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("+ Detail").small())
                    .on_hover_text("Draw a detail circle on a view and place a magnified detail")
                    .clicked()
                {
                    ws.tool = DrawTool::AddDetail;
                    ws.step = ToolStep::Idle;
                }
            });
        });

        kit::section(ui, "drw-info", "Document", true, |ui| {
            kit::prop_info(ui, "Name", Some(canvas.head.name.as_str()), "—");
            super::field(ui, "Title 1", &mut ws.title_1);
            super::field(ui, "Title 2", &mut ws.title_2);
            super::field(ui, "Sheet #", &mut ws.sheet_number);
            let sync = match canvas.head.freshness {
                Freshness::Current => "Up to date",
                Freshness::Stale => "Out of date — click Update",
                _ => canvas.head.freshness.as_str(),
            };
            kit::prop_info(ui, "Model sync", Some(sync), "—");
            let summary = format!(
                "{} view(s) · {} dim(s) · {} mark(s) · {} table(s)",
                canvas.views.len(),
                canvas.extras.dimensions.len(),
                canvas.extras.marks.len(),
                canvas.extras.tables.len()
            );
            kit::prop_info(ui, "Content", Some(&summary), "—");
        });

        kit::section(ui, "drw-status", "Status flags", false, |ui| {
            let mut st = canvas.extras.status.clone();
            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                changed |= ui.checkbox(&mut st.locked, "Locked").changed();
                changed |= ui.checkbox(&mut st.frozen, "Frozen").changed();
                changed |= ui.checkbox(&mut st.ready_for_issue, "Ready").changed();
                changed |= ui.checkbox(&mut st.issued, "Issued").changed();
            });
            if changed {
                *action = Some(EditorAction::SetStatusFlags(st));
            }
        });

        kit::section(ui, "drw-sheet", "Sheet & Layout", true, |ui| {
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
            kit::prop_row(ui, "Orient.", |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut ws.sheet_landscape, true, "Landscape");
                    ui.selectable_value(&mut ws.sheet_landscape, false, "Portrait");
                });
            });
            super::field(ui, "Frame, mm", &mut ws.sheet_frame);
            super::field(ui, "Project", &mut ws.sheet_project);
            super::field(ui, "Author", &mut ws.sheet_author);
            let mut color_mode = canvas.extras.color_mode;
            kit::prop_row(ui, "Colours", |ui| {
                egui::ComboBox::from_id_salt("ed-color-mode")
                    .width(ui.available_width())
                    .selected_text(color_mode.label())
                    .show_ui(ui, |ui| {
                        for m in [
                            DrawingColorMode::Color,
                            DrawingColorMode::Grayscale,
                            DrawingColorMode::BlackAndWhite,
                        ] {
                            if ui.selectable_value(&mut color_mode, m, m.label()).changed() {
                                *action = Some(EditorAction::SetColorMode(color_mode));
                            }
                        }
                    });
            });
            let mut show_grids = canvas.extras.default_view_settings.show_grids;
            let mut show_hidden = canvas
                .extras
                .default_view_settings
                .lines
                .hidden_lines
                .visible;
            let mut show_own_hidden = canvas
                .extras
                .default_view_settings
                .lines
                .own_hidden_lines
                .visible;
            let mut show_ref = canvas
                .extras
                .default_view_settings
                .lines
                .reference_lines
                .visible;
            let mut show_fillets = canvas.extras.default_view_settings.lines.show_fillet_lines;
            let mut show_frames = canvas.extras.show_view_frames;
            let mut show_marks = canvas.extras.show_auto_marks;
            kit::prop_row(ui, "Display", |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.checkbox(&mut show_grids, "Grids").changed() {
                        *action = Some(EditorAction::ToggleDefaultGrids(show_grids));
                    }
                    if ui.checkbox(&mut show_hidden, "Hidden").changed() {
                        *action = Some(EditorAction::ToggleLineKind {
                            which: 1,
                            visible: show_hidden,
                        });
                    }
                    if ui.checkbox(&mut show_own_hidden, "Own hidden").changed() {
                        *action = Some(EditorAction::ToggleLineKind {
                            which: 2,
                            visible: show_own_hidden,
                        });
                    }
                    if ui.checkbox(&mut show_ref, "Ref. lines").changed() {
                        *action = Some(EditorAction::ToggleLineKind {
                            which: 3,
                            visible: show_ref,
                        });
                    }
                    if ui.checkbox(&mut show_fillets, "Fillet radii").changed() {
                        *action = Some(EditorAction::ToggleDefaultFilletLines(show_fillets));
                    }
                    if ui.checkbox(&mut show_frames, "View frames").changed() {
                        *action = Some(EditorAction::ToggleViewFrames(show_frames));
                    }
                    if ui.checkbox(&mut show_marks, "Auto marks").changed() {
                        *action = Some(EditorAction::ToggleAutoMarks(show_marks));
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if theme::button(ui, Kind::Primary, "Apply sheet", !busy).clicked() {
                    *action = Some(EditorAction::ApplySheet);
                }
                if theme::button(ui, Kind::Secondary, "Arrange views", !busy).clicked() {
                    *action = Some(EditorAction::ArrangeViews);
                }
            });
        });

        kit::section(ui, "drw-vdef", "View defaults (all views)", false, |ui| {
            edit_view_label_fields(ui, &mut ws.default_view_edit);
            ui.separator();
            edit_view_display_fields(ui, "d-def", &mut ws.default_view_edit);
            ui.separator();
            edit_auto_dim_fields(ui, "d-def", &mut ws.default_view_edit);
            ui.separator();
            edit_auto_mark_fields(ui, "d-def", &mut ws.default_view_edit);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if theme::button(ui, Kind::Primary, "Apply to all views", !busy).clicked() {
                    *action = Some(EditorAction::ApplyDefaultViewSettings(true));
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Save defaults").small())
                    .clicked()
                {
                    *action = Some(EditorAction::ApplyDefaultViewSettings(false));
                }
            });
        });

        kit::section(ui, "drw-rev", "Revisions", false, |ui| {
            if canvas.extras.revisions.is_empty() {
                ui.label(
                    RichText::new("No revisions recorded.")
                        .size(11.0)
                        .color(palette.muted),
                );
            } else {
                for (idx, rev) in canvas.extras.revisions.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · {} · {}",
                                rev.mark, rev.date, rev.description
                            ))
                            .size(11.0),
                        );
                        if ui
                            .small_button("×")
                            .on_hover_text("Remove revision")
                            .clicked()
                        {
                            *action = Some(EditorAction::DeleteRevision(idx));
                        }
                    });
                }
                ui.separator();
            }
            super::field(ui, "Rev mark", &mut ws.rev_mark);
            super::field(ui, "Date", &mut ws.rev_date);
            super::field(ui, "By", &mut ws.rev_author);
            super::field(ui, "Note", &mut ws.rev_desc);
            if theme::button(ui, Kind::Secondary, "+ Add revision", !busy).clicked() {
                *action = Some(EditorAction::AddRevision);
            }
        });

        if !canvas.parts.is_empty() {
            let title = format!("Drawing content ({} parts)", canvas.parts.len());
            kit::section(ui, "drw-parts", &title, false, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new("+ Mark all parts").small())
                        .clicked()
                    {
                        *action = Some(EditorAction::AddAllMarks(None));
                    }
                    if ws.highlighted_part.is_some() && ui.small_button("Clear highlight").clicked()
                    {
                        ws.highlighted_part = None;
                    }
                });
                ui.add_space(4.0);
                for p in canvas.parts.iter().take(48) {
                    let m = p.mark.as_deref().unwrap_or("—");
                    let mark_cnt = canvas
                        .extras
                        .marks
                        .iter()
                        .filter(|mk| mk.element_id == Some(p.id))
                        .count();
                    let label = if mark_cnt > 0 {
                        format!("{m} · {} · {} [{mark_cnt}]", p.profile, p.name)
                    } else {
                        format!("{m} · {} · {}", p.profile, p.name)
                    };
                    let selected = ws.highlighted_part == Some(p.id);
                    if ui.selectable_label(selected, label).clicked() {
                        ws.highlighted_part = if selected { None } else { Some(p.id) };
                    }
                }
                if canvas.parts.len() > 48 {
                    ui.label(
                        RichText::new(format!("and {} more…", canvas.parts.len() - 48))
                            .size(11.0)
                            .color(palette.muted),
                    );
                }
            });
        }

        kit::section(ui, "drw-exp", "Export", false, |ui| {
            super::field(ui, "Folder", &mut ws.export_dir);
            let vers = canvas.versions.len().to_string();
            kit::prop_info(ui, "Published", Some(&vers), "0");
            ui.horizontal(|ui| {
                if theme::button(ui, Kind::Secondary, "Export SVG", !busy).clicked() {
                    *action = Some(EditorAction::Export(Format::Svg));
                }
                if theme::button(ui, Kind::Primary, "Export PDF", !busy).clicked() {
                    *action = Some(EditorAction::Export(Format::Pdf));
                }
            });
        });
    }

    fn draw_canvas_2d(
        &mut self,
        ui: &mut Ui,
        canvas: &DrawingCanvas,
        busy: bool,
        action: &mut Option<EditorAction>,
    ) {
        let ([sheet_w, sheet_h], inset) = sheet_dims(canvas);
        let color_mode = canvas.extras.color_mode;
        let ink = |c: Color32| color_for_mode(color_mode, c);
        let highlighted_part = self.drawing_workspace.highlighted_part;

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
        let pending_dim_anchor = self.drawing_workspace.pending_dim_anchor.clone();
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
            let primary_scale = canvas
                .views
                .first()
                .map_or(canvas.head.primary.scale_denominator, |v| {
                    v.scale_denominator
                });
            let scale_cell = if canvas.extras.sheet_number.trim().is_empty() {
                format!("1:{primary_scale}")
            } else {
                format!("1:{primary_scale}   ·   SH. {}", canvas.extras.sheet_number)
            };
            let drawing_cell = if canvas.extras.title_1.trim().is_empty() {
                canvas.head.name.clone()
            } else {
                format!("{} — {}", canvas.head.name, canvas.extras.title_1.trim())
            };
            let rows = [
                ("SCALE", scale_cell),
                ("AUTHOR", furniture.author.clone()),
                ("DRAWING", drawing_cell),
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
        if let Some(rev_table) = canvas.extras.revision_table([sheet_w, sheet_h], inset) {
            paint_table_2d(
                &painter,
                &rev_table,
                rev_table.origin_mm,
                &to_screen,
                zoom,
                false,
            );
        }

        // 3. Draw every view (grids, members + plates, auto dims, auto marks, titles).
        let mut snap_points: Vec<SnapPoint> = Vec::new();
        let mut snap_edges: Vec<SnapEdge> = Vec::new();
        let mut snap_circles: Vec<SnapCircle> = Vec::new();
        for view in &canvas.views {
            let orig = view_origin(view);
            let delta = [orig[0] - view.origin[0], orig[1] - view.origin[1]];
            let shift = |p: [f64; 2]| [p[0] + delta[0], p[1] + delta[1]];
            let is_selected =
                self.drawing_workspace.selected == Some(SheetSelection::View(view.id));
            let cfg = canvas.extras.settings_for_view(view.id);
            let mut view_visible_edges: Vec<([f64; 2], [f64; 2])> = Vec::new();

            if (canvas.extras.show_view_frames || is_selected)
                && let Some([lx, ly, hx, hy]) = view.bounds_mm
            {
                let pad = view_frame_pad(canvas, view);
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
                if cfg.place_fixed {
                    painter.text(
                        vrect.left_top() + vec2(4.0, 2.0),
                        egui::Align2::LEFT_TOP,
                        "FIXED",
                        FontId::proportional(9.0),
                        Color32::from_gray(110),
                    );
                }
            }

            // 3a. Projected structural grid lines & circular axis bubbles.
            if cfg.show_grids {
                let grid_color = ink(Color32::from_rgb(14, 116, 144));
                let grid_stroke = Stroke::new((0.25 * zoom).clamp(0.7, 1.4), grid_color);
                let bubble_stroke = Stroke::new((0.30 * zoom).clamp(0.9, 1.6), grid_color);
                let bubble_r = 3.5;
                let bubble_font = FontId::proportional((2.9 * zoom).clamp(7.0, 13.0));
                let mut v_grid_xs: Vec<f64> = Vec::new();
                let mut h_grid_ys: Vec<f64> = Vec::new();
                for g in &view.grid_lines {
                    let ga = shift(g.a_paper_mm);
                    let gb = shift(g.b_paper_mm);
                    paint_dash_dot_line(&painter, to_screen(ga), to_screen(gb), grid_stroke);
                    snap_edges.push(SnapEdge {
                        view_id: view.id,
                        a: ga,
                        b: gb,
                        is_grid: true,
                    });
                    if (ga[0] - gb[0]).abs() < 0.25 {
                        v_grid_xs.push(0.5 * (ga[0] + gb[0]));
                    } else if (ga[1] - gb[1]).abs() < 0.25 {
                        h_grid_ys.push(0.5 * (ga[1] + gb[1]));
                    }
                    let dx = gb[0] - ga[0];
                    let dy = gb[1] - ga[1];
                    let len = dx.hypot(dy);
                    if len > 0.5 {
                        let ux = dx / len;
                        let uy = dy / len;
                        let draw_bubble = |end: [f64; 2], sign: f64| {
                            let c = [end[0] + sign * ux * bubble_r, end[1] + sign * uy * bubble_r];
                            let sc = to_screen(c);
                            painter.circle_filled(sc, (bubble_r as f32) * zoom, Color32::WHITE);
                            painter.circle_stroke(sc, (bubble_r as f32) * zoom, bubble_stroke);
                            painter.text(
                                sc,
                                egui::Align2::CENTER_CENTER,
                                &g.label,
                                bubble_font.clone(),
                                grid_color,
                            );
                        };
                        match cfg.grid_bubbles {
                            GridBubbleMode::Both => {
                                draw_bubble(ga, -1.0);
                                draw_bubble(gb, 1.0);
                            }
                            GridBubbleMode::Start => draw_bubble(ga, -1.0),
                            GridBubbleMode::End => draw_bubble(gb, 1.0),
                            GridBubbleMode::None => {}
                        }
                    }
                }
                for &gx in &v_grid_xs {
                    for &gy in &h_grid_ys {
                        snap_points.push(SnapPoint {
                            view_id: view.id,
                            pos: [gx, gy],
                            kind: SnapKind::Grid,
                        });
                    }
                }
            }

            // 3b. Steel part geometry (Exact / Outline / Symbol + Content Manager highlight).
            let base_edge_width = match cfg.representation {
                PartRepresentation::Exact => (0.35 * zoom).clamp(1.0, 2.4),
                PartRepresentation::Outline => (0.28 * zoom).clamp(0.8, 1.8),
                PartRepresentation::Symbol => (0.22 * zoom).clamp(0.6, 1.4),
            };
            let hi_stroke = Stroke::new((0.7 * zoom).clamp(2.2, 3.8), theme::BRAND);
            if cfg.representation == PartRepresentation::Symbol {
                for part in &canvas.parts {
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
                        let st = if highlighted_part == Some(part.id) {
                            hi_stroke
                        } else {
                            Stroke::new(
                                (0.5 * zoom).clamp(1.4, 2.6),
                                ink(Color32::from_rgb(15, 23, 42)),
                            )
                        };
                        if (hi[0] - lo[0]) >= (hi[1] - lo[1]) {
                            let my = 0.5 * (lo[1] + hi[1]);
                            painter
                                .line_segment([to_screen([lo[0], my]), to_screen([hi[0], my])], st);
                        } else {
                            let mx = 0.5 * (lo[0] + hi[0]);
                            painter
                                .line_segment([to_screen([mx, lo[1]]), to_screen([mx, hi[1]])], st);
                        }
                    }
                }
            } else {
                let exact = cfg.representation == PartRepresentation::Exact;
                let line_col = |c: LineColor| {
                    let [r, g, b] = c.rgb();
                    ink(Color32::from_rgb(r, g, b))
                };
                let vis_stroke =
                    Stroke::new(base_edge_width, line_col(cfg.lines.visible_lines.color));
                let hid_stroke = Stroke::new(
                    (0.24 * zoom).clamp(0.7, 1.4),
                    line_col(cfg.lines.hidden_lines.color),
                );
                let own_stroke = Stroke::new(
                    (0.24 * zoom).clamp(0.7, 1.4),
                    line_col(cfg.lines.own_hidden_lines.color),
                );
                let fillet_stroke = Stroke::new(
                    (0.18 * zoom).clamp(0.55, 1.0),
                    ink(Color32::from_rgb(148, 163, 184)),
                );

                // Z-order: 1) Fillet radii (if enabled), 2) Hidden, 3) Own hidden, 4) Visible on top.
                if exact && cfg.lines.show_fillet_lines {
                    for edge in &view.edges {
                        if edge.category != EdgeLineKind::Fillet {
                            continue;
                        }
                        let a = shift(edge.paper_mm[0]);
                        let b = shift(edge.paper_mm[1]);
                        painter.line_segment([to_screen(a), to_screen(b)], fillet_stroke);
                    }
                }
                if exact && cfg.lines.hidden_lines.visible {
                    for edge in &view.edges {
                        if edge.category != EdgeLineKind::Hidden {
                            continue;
                        }
                        let a = shift(edge.paper_mm[0]);
                        let b = shift(edge.paper_mm[1]);
                        let st = if highlighted_part == Some(edge.element_id) {
                            hi_stroke
                        } else {
                            hid_stroke
                        };
                        paint_styled_line(
                            &painter,
                            to_screen(a),
                            to_screen(b),
                            cfg.lines.hidden_lines.style,
                            st,
                        );
                        push_edge_snaps(view.id, a, b, &mut snap_points, &mut snap_edges);
                    }
                }
                if exact && cfg.lines.own_hidden_lines.visible {
                    for edge in &view.edges {
                        if edge.category != EdgeLineKind::OwnHidden {
                            continue;
                        }
                        let a = shift(edge.paper_mm[0]);
                        let b = shift(edge.paper_mm[1]);
                        let st = if highlighted_part == Some(edge.element_id) {
                            hi_stroke
                        } else {
                            own_stroke
                        };
                        paint_styled_line(
                            &painter,
                            to_screen(a),
                            to_screen(b),
                            cfg.lines.own_hidden_lines.style,
                            st,
                        );
                        push_edge_snaps(view.id, a, b, &mut snap_points, &mut snap_edges);
                    }
                }
                if cfg.lines.visible_lines.visible {
                    for edge in &view.edges {
                        if edge.category != EdgeLineKind::Visible {
                            continue;
                        }
                        let a = shift(edge.paper_mm[0]);
                        let b = shift(edge.paper_mm[1]);
                        let st = if highlighted_part == Some(edge.element_id) {
                            hi_stroke
                        } else {
                            vis_stroke
                        };
                        paint_styled_line(
                            &painter,
                            to_screen(a),
                            to_screen(b),
                            cfg.lines.visible_lines.style,
                            st,
                        );
                        push_edge_snaps(view.id, a, b, &mut snap_points, &mut snap_edges);
                        view_visible_edges.push((a, b));
                    }
                }
                // Detect circular bolt-hole loops for Center snap and 1-click Ø/R dimensioning.
                detect_circle_snaps(
                    view.id,
                    &view_visible_edges,
                    &mut snap_points,
                    &mut snap_circles,
                );
            }
            if cfg.lines.reference_lines.visible || cfg.show_center_lines {
                let [rr, rg, rb] = cfg.lines.reference_lines.color.rgb();
                let cl_stroke = Stroke::new(
                    (0.22 * zoom).clamp(0.7, 1.2),
                    ink(Color32::from_rgb(rr, rg, rb)),
                );
                for part in &canvas.parts {
                    let mut lo = [f64::INFINITY; 2];
                    let mut hi = [f64::NEG_INFINITY; 2];
                    for edge in &view.edges {
                        if edge.element_id == part.id && edge.category != EdgeLineKind::Fillet {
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
                        let mx = 0.5 * (lo[0] + hi[0]);
                        let my = 0.5 * (lo[1] + hi[1]);
                        if (hi[0] - lo[0]) >= (hi[1] - lo[1]) {
                            paint_styled_line(
                                &painter,
                                to_screen([lo[0] - 1.5, my]),
                                to_screen([hi[0] + 1.5, my]),
                                cfg.lines.reference_lines.style,
                                cl_stroke,
                            );
                        } else {
                            paint_styled_line(
                                &painter,
                                to_screen([mx, lo[1] - 1.5]),
                                to_screen([mx, hi[1] + 1.5]),
                                cfg.lines.reference_lines.style,
                                cl_stroke,
                            );
                        }
                    }
                }
            }

            let cut_stroke = Stroke::new(
                (0.6 * zoom).clamp(1.6, 3.2),
                ink(Color32::from_rgb(0, 60, 140)),
            );
            for contour in &view.cut_contours {
                let pts: Vec<Pos2> = contour.iter().map(|p| to_screen(shift(*p))).collect();
                if pts.len() >= 3 {
                    painter.add(egui::Shape::convex_polygon(
                        pts.clone(),
                        if color_mode == DrawingColorMode::Color {
                            Color32::from_rgba_unmultiplied(59, 130, 246, 40)
                        } else {
                            Color32::from_rgba_unmultiplied(120, 120, 120, 35)
                        },
                        Stroke::NONE,
                    ));
                    for i in 0..pts.len() {
                        if let (Some(&p0), Some(&p1)) = (pts.get(i), pts.get((i + 1) % pts.len())) {
                            painter.line_segment([p0, p1], cut_stroke);
                        }
                        if let (Some(&c0), Some(&c1)) =
                            (contour.get(i), contour.get((i + 1) % contour.len()))
                        {
                            push_edge_snaps(
                                view.id,
                                shift(c0),
                                shift(c1),
                                &mut snap_points,
                                &mut snap_edges,
                            );
                        }
                    }
                }
            }

            if let Some((dc, dr)) = view.detail_ring {
                painter.circle_stroke(
                    to_screen(shift(dc)),
                    (dr as f32) * zoom,
                    Stroke::new(1.0, ink(Color32::from_rgb(30, 64, 175))),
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
                let det_color = ink(Color32::from_rgb(180, 83, 9));
                painter.circle_stroke(
                    to_screen(pc),
                    (r as f32) * zoom,
                    Stroke::new(1.1, det_color),
                );
                if let Some(title) = &view.title {
                    painter.text(
                        to_screen([pc[0] + r * 0.75 + 1.5, pc[1] + r * 0.75 + 1.5]),
                        egui::Align2::LEFT_BOTTOM,
                        title,
                        FontId::proportional((3.2 * zoom).clamp(8.0, 14.0)),
                        det_color,
                    );
                }
            }

            // 3d. Automatic part marks (composable elements + frame).
            if canvas.extras.show_auto_marks && cfg.auto_marks.enabled {
                let mark_color = ink(Color32::from_rgb(15, 118, 110));
                let mh = cfg.auto_marks.text_height_mm.clamp(1.8, 8.0);
                let mark_font = FontId::proportional((mh as f32 * zoom).clamp(7.5, 14.0));
                let mut seen_el = std::collections::BTreeSet::new();
                for part in &canvas.parts {
                    if !seen_el.insert(part.id) {
                        continue;
                    }
                    let label = format_part_mark_elements(part, &cfg.auto_marks.elements);
                    if label.is_empty() {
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
                        let tx = lo[0];
                        let ty = hi[1] + 2.0;
                        let est_w = (label.chars().count() as f64 * mh * 0.7 + 2.0).max(6.0);
                        match cfg.auto_marks.frame {
                            MarkFrame::Box => {
                                let r = Rect::from_min_max(
                                    to_screen([tx - 1.0, ty + mh + 1.0]),
                                    to_screen([tx + est_w, ty - 0.6]),
                                );
                                painter.rect_filled(r, 0.0, Color32::WHITE);
                                painter.rect_stroke(
                                    r,
                                    0.0,
                                    Stroke::new(0.8, mark_color),
                                    StrokeKind::Inside,
                                );
                            }
                            MarkFrame::Circle => {
                                let r = (est_w * 0.45).max(mh * 0.85);
                                let c = to_screen([tx + est_w * 0.4, ty + mh * 0.5]);
                                painter.circle_filled(c, (r as f32) * zoom, Color32::WHITE);
                                painter.circle_stroke(
                                    c,
                                    (r as f32) * zoom,
                                    Stroke::new(0.8, mark_color),
                                );
                            }
                            MarkFrame::Underline => {
                                painter.line_segment(
                                    [to_screen([tx, ty - 0.4]), to_screen([tx + est_w, ty - 0.4])],
                                    Stroke::new(0.8, mark_color),
                                );
                            }
                            MarkFrame::None => {}
                        }
                        painter.text(
                            to_screen([tx, ty]),
                            egui::Align2::LEFT_BOTTOM,
                            label,
                            mark_font.clone(),
                            mark_color,
                        );
                    }
                }
            }

            if cfg.label.position != ViewLabelPosition::Hidden {
                let title_text = cfg
                    .label
                    .format_title(view.title.as_deref(), view.scale_denominator);
                if !title_text.is_empty() {
                    let mut base_pad = if cfg.show_grids {
                        cfg.grid_extension_mm + 9.0
                    } else {
                        6.0
                    };
                    if cfg.auto_dims.overall_dimensions || cfg.auto_dims.grid_dimensions {
                        let bubble_pad =
                            if cfg.show_grids && cfg.grid_bubbles != GridBubbleMode::None {
                                8.5
                            } else {
                                0.0
                            };
                        let dim_off = cfg.auto_dims.offset_mm.max(8.0)
                            + if cfg.show_grids {
                                cfg.grid_extension_mm + bubble_pad
                            } else {
                                0.0
                            };
                        if (cfg.label.position == ViewLabelPosition::Bottom
                            && cfg.auto_dims.overall_dimensions)
                            || (cfg.label.position == ViewLabelPosition::Top
                                && cfg.auto_dims.grid_dimensions)
                        {
                            base_pad = base_pad.max(dim_off + 5.5);
                        }
                    }
                    let pad = base_pad + cfg.label.offset_mm;
                    let (title_pos, align) = match view.bounds_mm {
                        Some([lx, ly, hx, hy]) => {
                            let (x, h_align) = match cfg.label.align {
                                ViewLabelAlign::Left => (lx, egui::Align::LEFT),
                                ViewLabelAlign::Center => (0.5 * (lx + hx), egui::Align::Center),
                                ViewLabelAlign::Right => (hx, egui::Align::RIGHT),
                            };
                            let (y, v_align) = match cfg.label.position {
                                ViewLabelPosition::Top => (hy + pad, egui::Align::BOTTOM),
                                ViewLabelPosition::Bottom | ViewLabelPosition::Hidden => {
                                    (ly - pad, egui::Align::TOP)
                                }
                            };
                            (shift([x, y]), egui::Align2([h_align, v_align]))
                        }
                        None => (orig, egui::Align2::CENTER_TOP),
                    };
                    let font_px =
                        ((cfg.label.text_height_mm.clamp(2.0, 8.0) as f32) * zoom).clamp(8.0, 18.0);
                    painter.text(
                        to_screen(title_pos),
                        align,
                        title_text,
                        FontId::proportional(font_px),
                        Color32::BLACK,
                    );
                }
            }
        }

        // 4. Primary associative dimension (suppressed on GA & Assembly sheets when hidden).
        if !canvas.extras.hide_primary_dim
            && let Some(dim) = &canvas.primary_dimension
        {
            let dim_color = ink(Color32::from_rgb(0, 100, 160));
            let dim_stroke = Stroke::new(1.0, dim_color);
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
                dim_color,
            );
        }

        // 5. Section callout traces & depth box on parent views.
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
                let is_sel = self.drawing_workspace.selected
                    == Some(SheetSelection::View(callout.section_id));
                let sec_col = if is_sel {
                    theme::BRAND
                } else {
                    ink(Color32::from_rgb(185, 28, 28))
                };
                // Draw Tekla viewing-depth box when the section view is selected.
                if is_sel && parent.scale_denominator > 0.0 {
                    let fwd = callout
                        .depth_forward_mm
                        .map(|d| d / parent.scale_denominator)
                        .unwrap_or(0.0);
                    let bwd = callout.depth_behind_mm / parent.scale_denominator;
                    if fwd > 0.2 || bwd > 0.2 {
                        let p0 = [a[0] - nx * bwd, a[1] - ny * bwd];
                        let p1 = [b[0] - nx * bwd, b[1] - ny * bwd];
                        let p2 = [b[0] + nx * fwd, b[1] + ny * fwd];
                        let p3 = [a[0] + nx * fwd, a[1] + ny * fwd];
                        painter.add(egui::Shape::convex_polygon(
                            vec![to_screen(p0), to_screen(p1), to_screen(p2), to_screen(p3)],
                            Color32::from_rgba_unmultiplied(0, 180, 216, 26),
                            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 180, 216, 170)),
                        ));
                    }
                }
                let stroke = Stroke::new(if is_sel { 2.0 } else { 1.5 }, sec_col);
                paint_dash_dot_line(&painter, to_screen(a), to_screen(b), stroke);
                for pt in [a, b] {
                    let tip = [pt[0] + nx * 6.5, pt[1] + ny * 6.5];
                    painter.line_segment([to_screen(pt), to_screen(tip)], stroke);
                    // Crisp filled arrowhead pointing in the viewing direction.
                    let head_l = [tip[0] - nx * 2.2 - ux * 1.1, tip[1] - ny * 2.2 - uy * 1.1];
                    let head_r = [tip[0] - nx * 2.2 + ux * 1.1, tip[1] - ny * 2.2 + uy * 1.1];
                    painter.add(egui::Shape::convex_polygon(
                        vec![to_screen(tip), to_screen(head_l), to_screen(head_r)],
                        sec_col,
                        Stroke::NONE,
                    ));
                    painter.text(
                        to_screen([tip[0] + nx * 2.6, tip[1] + ny * 2.6]),
                        egui::Align2::CENTER_CENTER,
                        &callout.label,
                        FontId::proportional((3.6 * zoom).clamp(9.0, 16.0)),
                        sec_col,
                    );
                }
            }
        }

        // 6. User-placed model-scale dimensions (linear, angular, radial/diameter + live drag & anchor grips!).
        for dim in &canvas.extras.dimensions {
            let Some(view) = canvas.views.iter().find(|v| v.id == dim.view_id) else {
                continue;
            };
            let orig = view_origin(view);
            let mut a = [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]];
            let mut b = [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]];
            if let Some((id, is_end, new_rel)) = &pending_dim_anchor
                && id == &dim.id
            {
                let p = [orig[0] + new_rel[0], orig[1] + new_rel[1]];
                if *is_end {
                    b = p;
                } else {
                    a = p;
                }
            }
            let offset = if let Some((id, off)) = &pending_dim_offset
                && id == &dim.id
            {
                *off
            } else {
                dim.offset_mm
            };
            let is_sel =
                self.drawing_workspace.selected == Some(SheetSelection::Dimension(dim.id.clone()));
            let color = if is_sel {
                theme::BRAND
            } else {
                ink(Color32::from_rgb(3, 105, 161))
            };
            let stroke = Stroke::new(if is_sel { 1.7 } else { 1.0 }, color);
            let paint_grip = |p: [f64; 2]| {
                let s = to_screen(p);
                painter.circle_filled(s, 4.5, theme::BRAND);
                painter.circle_stroke(s, 4.5, Stroke::new(1.4, Color32::WHITE));
            };

            match dim.orientation {
                DimOrientation::Angular => {
                    let Some(v_rel) = dim.vertex_rel_mm else {
                        continue;
                    };
                    let v = [orig[0] + v_rel[0], orig[1] + v_rel[1]];
                    let Some(geom) = angular_dim_geometry(v, a, b, offset) else {
                        continue;
                    };
                    let w0 = witness_segment(a, geom.arc_start);
                    let w1 = witness_segment(b, geom.arc_end);
                    painter.line_segment([to_screen(w0[0]), to_screen(w0[1])], stroke);
                    painter.line_segment([to_screen(w1[0]), to_screen(w1[1])], stroke);
                    let pts: Vec<Pos2> = geom.arc_points.iter().map(|p| to_screen(*p)).collect();
                    painter.add(egui::Shape::line(pts, stroke));
                    painter.circle_filled(to_screen(geom.arc_start), 2.2, color);
                    painter.circle_filled(to_screen(geom.arc_end), 2.2, color);
                    let label = dim.format_label(geom.angle_deg);
                    if !label.is_empty() {
                        painter.text(
                            to_screen(geom.label_pos),
                            egui::Align2::CENTER_CENTER,
                            label,
                            FontId::proportional(
                                (dim.text_height_mm as f32 * zoom).clamp(7.5, 15.0),
                            ),
                            color,
                        );
                    }
                    if is_sel {
                        paint_grip(a);
                        paint_grip(b);
                    }
                    continue;
                }
                DimOrientation::Radial | DimOrientation::Diameter => {
                    let is_diam = dim.orientation == DimOrientation::Diameter;
                    let Some(geom) =
                        radial_dim_geometry(a, b, offset, is_diam, view.scale_denominator)
                    else {
                        continue;
                    };
                    painter.line_segment(
                        [to_screen(geom.line_start), to_screen(geom.line_end)],
                        stroke,
                    );
                    painter.line_segment(
                        [to_screen(geom.line_end), to_screen(geom.shelf_end)],
                        stroke,
                    );
                    paint_dim_terminators_2d(
                        &painter,
                        geom.line_start,
                        geom.rim,
                        dim.arrow_style,
                        &to_screen,
                        zoom,
                        color,
                    );
                    let label = dim.format_label(geom.model_mm);
                    if !label.is_empty() {
                        let tx = geom.line_end[0].min(geom.shelf_end[0]) + 1.0;
                        painter.text(
                            to_screen([tx, geom.line_end[1] + 1.0]),
                            egui::Align2::LEFT_BOTTOM,
                            label,
                            FontId::proportional(
                                (dim.text_height_mm as f32 * zoom).clamp(7.5, 15.0),
                            ),
                            color,
                        );
                    }
                    if is_sel {
                        paint_grip(a);
                        paint_grip(b);
                    }
                    continue;
                }
                _ => {}
            }

            let Some((la, lb, model_mm)) =
                dimension_geometry(a, b, dim.orientation, offset, view.scale_denominator)
            else {
                continue;
            };
            let w0 = witness_segment(a, la);
            let w1 = witness_segment(b, lb);
            painter.line_segment([to_screen(w0[0]), to_screen(w0[1])], stroke);
            painter.line_segment([to_screen(w1[0]), to_screen(w1[1])], stroke);
            painter.line_segment([to_screen(la), to_screen(lb)], stroke);
            paint_dim_terminators_2d(&painter, la, lb, dim.arrow_style, &to_screen, zoom, color);
            let label = dim.format_label(model_mm);
            if !label.is_empty() {
                let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
                let vertical = (lb[1] - la[1]).abs() > (lb[0] - la[0]).abs();
                let (pos, align) = if vertical {
                    if offset < 0.0 {
                        ([mid[0] - 1.8, mid[1]], egui::Align2::RIGHT_CENTER)
                    } else {
                        ([mid[0] + 1.8, mid[1]], egui::Align2::LEFT_CENTER)
                    }
                } else {
                    match dim.text_placement {
                        DimTextPlacement::Above => {
                            ([mid[0], mid[1] + 1.4], egui::Align2::CENTER_BOTTOM)
                        }
                        DimTextPlacement::Centered => (mid, egui::Align2::CENTER_CENTER),
                    }
                };
                painter.text(
                    to_screen(pos),
                    align,
                    label,
                    FontId::proportional((dim.text_height_mm as f32 * zoom).clamp(7.5, 15.0)),
                    color,
                );
            }
            if is_sel {
                paint_grip(a);
                paint_grip(b);
            }
        }

        // 7. User-placed Part Marks with Leaders, frames & opaque masks.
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
                ink(Color32::from_rgb(15, 118, 110))
            };
            let stroke = Stroke::new(if is_sel { 1.7 } else { 1.1 }, color);
            let h = mark.text_height_mm.clamp(1.8, 10.0);
            let est_w = (mark.text.chars().count().max(1) as f64 * h * 0.72 + 2.5).max(10.0);
            let dir = if pos[0] >= anchor[0] { 1.0 } else { -1.0 };
            let shelf_end = [pos[0] + dir * est_w, pos[1]];
            if mark.leader == LeaderMode::Always {
                painter.line_segment([to_screen(anchor), to_screen(pos)], stroke);
                painter.circle_filled(to_screen(anchor), 2.5, color);
            }
            let x0 = pos[0].min(shelf_end[0]);
            let x1 = pos[0].max(shelf_end[0]);
            let y0 = pos[1];
            let y1 = pos[1] + h + 2.2;
            let text_box = Rect::from_min_max(to_screen([x0, y1]), to_screen([x1, y0]));
            match mark.frame {
                MarkFrame::Underline => {
                    if mark.background_opaque {
                        painter.rect_filled(text_box, 0.0, Color32::WHITE);
                    }
                    painter.line_segment([to_screen(pos), to_screen(shelf_end)], stroke);
                }
                MarkFrame::Box => {
                    if mark.background_opaque {
                        painter.rect_filled(text_box, 0.0, Color32::WHITE);
                    }
                    painter.rect_stroke(text_box, 0.0, stroke, StrokeKind::Inside);
                }
                MarkFrame::Circle => {
                    let r = (est_w * 0.5).max(h * 0.9);
                    let c = to_screen([pos[0] + dir * r, pos[1] + h * 0.5]);
                    if mark.background_opaque {
                        painter.circle_filled(c, (r as f32) * zoom, Color32::WHITE);
                    }
                    painter.circle_stroke(c, (r as f32) * zoom, stroke);
                }
                MarkFrame::None => {
                    if mark.background_opaque {
                        painter.rect_filled(text_box, 0.0, Color32::WHITE);
                    }
                }
            }
            let tx = x0 + 1.2;
            painter.text(
                to_screen([tx, pos[1] + 1.0]),
                egui::Align2::LEFT_BOTTOM,
                &mark.text,
                FontId::proportional((h as f32 * zoom).clamp(8.0, 15.0)),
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

        // 10. Pointer hover snap & live rubber-band preview (BIMCraft-style multi-kind snap + live mm chain).
        let hover_screen = response.hover_pos();
        let dragging_anchor = matches!(
            self.drawing_workspace.drag,
            Some(CanvasDrag::MoveDimAnchor { .. })
        );
        let use_snap = dragging_anchor
            || matches!(
                self.drawing_workspace.tool,
                DrawTool::DimHorizontal
                    | DrawTool::DimVertical
                    | DrawTool::DimAligned
                    | DrawTool::DimAngular
                    | DrawTool::DimRadial
                    | DrawTool::AddSection
                    | DrawTool::AddMark
                    | DrawTool::AddDetail
            );
        let snap_hit: Option<SnapHit> = hover_screen.and_then(|pos| {
            if !use_snap {
                return None;
            }
            let raw = to_paper(pos);
            find_best_snap(raw, &snap_points, &snap_edges, 12.0 / f64::from(zoom))
        });
        let snapped_hover = hover_screen.map(|pos| {
            let raw = to_paper(pos);
            if let Some(hit) = snap_hit {
                if let Some(edge) = hit.edge {
                    painter.line_segment(
                        [to_screen(edge.a), to_screen(edge.b)],
                        Stroke::new(2.4, Color32::from_rgba_unmultiplied(0, 180, 216, 175)),
                    );
                }
                paint_snap_marker(&painter, to_screen(hit.pos), hit.kind);
                (Some(hit.view_id), hit.pos)
            } else {
                (find_view_at(canvas, raw, &view_origin), raw)
            }
        });

        // Commit an active dimension chain immediately via Enter or quick right-click.
        if !busy
            && !ui.ctx().egui_wants_keyboard_input()
            && let ToolStep::DimChain {
                view_id,
                points,
                forced_orient,
                locked_offset,
            } = self.drawing_workspace.step.clone()
            && points.len() >= 2
            && (ui.input(|i| i.key_pressed(egui::Key::Enter)) || response.secondary_clicked())
        {
            let cur = snapped_hover
                .map(|(_, p)| p)
                .unwrap_or_else(|| points.last().copied().unwrap_or([0.0, 0.0]));
            let orient =
                resolve_chain_orientation(self.drawing_workspace.tool, forced_orient, &points, cur);
            let (segments, offset_mm) = build_chain_segments(&points, cur, orient, locked_offset);
            if !segments.is_empty() {
                *action = Some(EditorAction::AddDimensionChain {
                    view_id,
                    segments,
                    orientation: orient,
                    offset_mm,
                });
            }
            self.drawing_workspace.step = ToolStep::Idle;
        }

        // Allow pressing Enter during Tekla Section step 4 (`SectionDepth2`) to keep 0 mm behind
        // and advance immediately to section placement.
        if !busy
            && !ui.ctx().egui_wants_keyboard_input()
            && ui.input(|i| i.key_pressed(egui::Key::Enter))
            && let ToolStep::SectionDepth2 {
                parent_view_id,
                a_paper_mm,
                b_paper_mm,
                plane,
                cut_mm,
                side,
                arrow_side,
                depth_forward_mm,
            } = self.drawing_workspace.step.clone()
        {
            self.drawing_workspace.step = ToolStep::SectionPlace {
                parent_view_id,
                a_paper_mm,
                b_paper_mm,
                plane,
                cut_mm,
                side,
                arrow_side,
                depth_forward_mm: (depth_forward_mm > 1.0).then_some(depth_forward_mm),
                depth_behind_mm: 0.0,
            };
        }

        if let Some((_, cur_paper)) = snapped_hover {
            let preview_stroke = Stroke::new(1.5, theme::BRAND);
            let dim_font = FontId::proportional((2.8 * zoom).clamp(9.0, 14.0));
            match (&self.drawing_workspace.tool, &self.drawing_workspace.step) {
                (DrawTool::AddView, _) => {
                    let ghost = Rect::from_center_size(
                        to_screen(cur_paper),
                        vec2(
                            (60.0 * zoom).clamp(48.0, 180.0),
                            (45.0 * zoom).clamp(36.0, 130.0),
                        ),
                    );
                    painter.rect_stroke(ghost, 2.0, preview_stroke, StrokeKind::Inside);
                    painter.text(
                        ghost.center(),
                        egui::Align2::CENTER_CENTER,
                        format!(
                            "{}\n1:{}",
                            self.drawing_workspace.new_view_title,
                            self.drawing_workspace.new_view_scale
                        ),
                        FontId::proportional(11.5),
                        theme::BRAND,
                    );
                }
                (DrawTool::AddSection, ToolStep::Point1 { paper_mm, .. }) => {
                    let sec_stroke = Stroke::new(1.8, Color32::from_rgb(220, 38, 38));
                    let end = if ui.input(|i| i.modifiers.shift) {
                        snap_hv(*paper_mm, cur_paper)
                    } else {
                        cur_paper
                    };
                    paint_dash_dot_line(&painter, to_screen(*paper_mm), to_screen(end), sec_stroke);
                }
                (
                    DrawTool::AddSection,
                    ToolStep::SectionDepth1 {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        ..
                    },
                ) => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == *parent_view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    let sec_col = Color32::from_rgb(220, 38, 38);
                    let sec_stroke = Stroke::new(1.8, sec_col);
                    paint_dash_dot_line(
                        &painter,
                        to_screen(*a_paper_mm),
                        to_screen(*b_paper_mm),
                        sec_stroke,
                    );
                    let (arrow_side, fwd_paper) =
                        section_signed_depth(*a_paper_mm, *b_paper_mm, cur_paper);
                    let fwd_paper = fwd_paper.abs().max(1.0);
                    paint_section_depth_box(
                        &painter,
                        *a_paper_mm,
                        *b_paper_mm,
                        arrow_side,
                        fwd_paper,
                        0.0,
                        &self.drawing_workspace.section_label,
                        &to_screen,
                        sec_col,
                    );
                    paint_hud_pill(
                        &painter,
                        to_screen(cur_paper) + vec2(0.0, -18.0),
                        &format!("Depth forward: {:.0} mm", fwd_paper * scale),
                        theme::BRAND,
                    );
                }
                (
                    DrawTool::AddSection,
                    ToolStep::SectionDepth2 {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        arrow_side,
                        depth_forward_mm,
                        ..
                    },
                ) => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == *parent_view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    let sec_col = Color32::from_rgb(220, 38, 38);
                    let sec_stroke = Stroke::new(1.8, sec_col);
                    paint_dash_dot_line(
                        &painter,
                        to_screen(*a_paper_mm),
                        to_screen(*b_paper_mm),
                        sec_stroke,
                    );
                    let (cur_side, dist_paper) =
                        section_signed_depth(*a_paper_mm, *b_paper_mm, cur_paper);
                    let bwd_paper = if cur_side * *arrow_side < 0.0 {
                        dist_paper.abs()
                    } else {
                        0.0
                    };
                    let fwd_paper = *depth_forward_mm / scale.max(1.0);
                    paint_section_depth_box(
                        &painter,
                        *a_paper_mm,
                        *b_paper_mm,
                        *arrow_side,
                        fwd_paper,
                        bwd_paper,
                        &self.drawing_workspace.section_label,
                        &to_screen,
                        sec_col,
                    );
                    paint_hud_pill(
                        &painter,
                        to_screen(cur_paper) + vec2(0.0, -18.0),
                        &format!(
                            "Fwd: {:.0} mm · Bwd: {:.0} mm (Click / Enter)",
                            depth_forward_mm,
                            bwd_paper * scale
                        ),
                        theme::BRAND,
                    );
                }
                (
                    DrawTool::AddSection,
                    ToolStep::SectionPlace {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        arrow_side,
                        depth_forward_mm,
                        depth_behind_mm,
                        ..
                    },
                ) => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == *parent_view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    let sec_col = Color32::from_rgb(220, 38, 38);
                    let sec_stroke = Stroke::new(1.8, sec_col);
                    paint_dash_dot_line(
                        &painter,
                        to_screen(*a_paper_mm),
                        to_screen(*b_paper_mm),
                        sec_stroke,
                    );
                    paint_section_depth_box(
                        &painter,
                        *a_paper_mm,
                        *b_paper_mm,
                        *arrow_side,
                        depth_forward_mm.unwrap_or(0.0) / scale.max(1.0),
                        *depth_behind_mm / scale.max(1.0),
                        &self.drawing_workspace.section_label,
                        &to_screen,
                        sec_col,
                    );
                    let ghost = Rect::from_center_size(
                        to_screen(cur_paper),
                        vec2(
                            (55.0 * zoom).clamp(44.0, 160.0),
                            (42.0 * zoom).clamp(36.0, 120.0),
                        ),
                    );
                    painter.rect_stroke(ghost, 2.0, preview_stroke, StrokeKind::Inside);
                    painter.text(
                        ghost.center(),
                        egui::Align2::CENTER_CENTER,
                        format!(
                            "SECTION {0}-{0}\n1:{1}",
                            self.drawing_workspace.section_label,
                            self.drawing_workspace.section_scale
                        ),
                        FontId::proportional(11.5),
                        theme::BRAND,
                    );
                }
                (DrawTool::AddDetail, ToolStep::Point1 { paper_mm, .. }) => {
                    let r = (cur_paper[0] - paper_mm[0]).hypot(cur_paper[1] - paper_mm[1]);
                    painter.circle_stroke(to_screen(*paper_mm), (r as f32) * zoom, preview_stroke);
                }
                (
                    DrawTool::AddDetail,
                    ToolStep::DetailPlace {
                        center_paper_mm,
                        radius_mm,
                        ..
                    },
                ) => {
                    painter.circle_stroke(
                        to_screen(*center_paper_mm),
                        (*radius_mm as f32) * zoom,
                        Stroke::new(1.5, Color32::from_rgb(180, 83, 9)),
                    );
                    let r_px = (*radius_mm as f32 * zoom * 1.6).clamp(24.0, 90.0);
                    painter.circle_stroke(to_screen(cur_paper), r_px, preview_stroke);
                    painter.text(
                        to_screen(cur_paper),
                        egui::Align2::CENTER_CENTER,
                        &self.drawing_workspace.detail_label,
                        FontId::proportional(11.5),
                        theme::BRAND,
                    );
                }
                (
                    DrawTool::DimHorizontal | DrawTool::DimVertical | DrawTool::DimAligned,
                    ToolStep::DimChain {
                        view_id,
                        points,
                        forced_orient,
                        locked_offset,
                    },
                ) => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == *view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    for pt in points {
                        let s = to_screen(*pt);
                        painter.circle_filled(s, 3.8, Color32::from_rgb(22, 163, 74));
                        painter.circle_stroke(s, 3.8, Stroke::new(1.2, Color32::WHITE));
                    }
                    if points.len() == 1
                        && let Some(&p0) = points.first()
                    {
                        // Live tracking line + real-time model measurement pill before 2nd click!
                        let dx = (cur_paper[0] - p0[0]).abs();
                        let dy = (cur_paper[1] - p0[1]).abs();
                        let orient = resolve_chain_orientation(
                            self.drawing_workspace.tool,
                            *forced_orient,
                            &[p0, cur_paper],
                            cur_paper,
                        );
                        let dist_mm = match orient {
                            DimOrientation::Horizontal => dx * scale,
                            DimOrientation::Vertical => dy * scale,
                            _ => dx.hypot(dy) * scale,
                        };
                        painter.line_segment([to_screen(p0), to_screen(cur_paper)], preview_stroke);
                        if dist_mm >= 0.5 {
                            let mid_s = to_screen([
                                0.5 * (p0[0] + cur_paper[0]),
                                0.5 * (p0[1] + cur_paper[1]),
                            ]);
                            let tag = format!("{:.0} mm ({})", dist_mm, orient.label());
                            paint_hud_pill(&painter, mid_s + vec2(0.0, -14.0), &tag, theme::BRAND);
                        }
                    } else if points.len() >= 2 {
                        let orient = resolve_chain_orientation(
                            self.drawing_workspace.tool,
                            *forced_orient,
                            points,
                            cur_paper,
                        );
                        let (segments, offset) =
                            build_chain_segments(points, cur_paper, orient, *locked_offset);
                        for (a, b) in &segments {
                            if let Some((la, lb, model_mm)) =
                                dimension_geometry(*a, *b, orient, offset, scale)
                            {
                                let w0 = witness_segment(*a, la);
                                let w1 = witness_segment(*b, lb);
                                painter.line_segment(
                                    [to_screen(w0[0]), to_screen(w0[1])],
                                    preview_stroke,
                                );
                                painter.line_segment(
                                    [to_screen(w1[0]), to_screen(w1[1])],
                                    preview_stroke,
                                );
                                painter
                                    .line_segment([to_screen(la), to_screen(lb)], preview_stroke);
                                paint_dim_terminators_2d(
                                    &painter,
                                    la,
                                    lb,
                                    self.drawing_workspace.dim_arrow,
                                    &to_screen,
                                    zoom,
                                    theme::BRAND,
                                );
                                let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
                                let txt = format!(
                                    "{}{:.*}",
                                    self.drawing_workspace.dim_prefix,
                                    usize::from(self.drawing_workspace.dim_decimals.min(3)),
                                    model_mm
                                );
                                let vertical = (lb[1] - la[1]).abs() > (lb[0] - la[0]).abs();
                                let (pos, align) = if vertical {
                                    if offset < 0.0 {
                                        ([mid[0] - 1.8, mid[1]], egui::Align2::RIGHT_CENTER)
                                    } else {
                                        ([mid[0] + 1.8, mid[1]], egui::Align2::LEFT_CENTER)
                                    }
                                } else {
                                    ([mid[0], mid[1] + 1.4], egui::Align2::CENTER_BOTTOM)
                                };
                                painter.text(
                                    to_screen(pos),
                                    align,
                                    txt,
                                    dim_font.clone(),
                                    theme::BRAND,
                                );
                            }
                        }
                        if snap_hit.is_none() {
                            paint_hud_pill(
                                &painter,
                                to_screen(cur_paper) + vec2(0.0, -18.0),
                                &format!(
                                    "Click to place {} seg(s) · {}",
                                    segments.len(),
                                    orient.label()
                                ),
                                Color32::from_rgb(22, 163, 74),
                            );
                        }
                    }
                }
                (
                    DrawTool::DimAngular,
                    ToolStep::DimAngular {
                        vertex,
                        ray_a,
                        ray_b,
                        ..
                    },
                ) => {
                    painter.circle_filled(to_screen(*vertex), 3.8, Color32::from_rgb(22, 163, 74));
                    match (ray_a, ray_b) {
                        (None, _) => {
                            painter.line_segment(
                                [to_screen(*vertex), to_screen(cur_paper)],
                                preview_stroke,
                            );
                        }
                        (Some(ra), None) => {
                            painter
                                .line_segment([to_screen(*vertex), to_screen(*ra)], preview_stroke);
                            painter.line_segment(
                                [to_screen(*vertex), to_screen(cur_paper)],
                                preview_stroke,
                            );
                            if let Some(geom) = angular_dim_geometry(*vertex, *ra, cur_paper, 12.0)
                            {
                                let pts: Vec<Pos2> =
                                    geom.arc_points.iter().map(|p| to_screen(*p)).collect();
                                painter.add(egui::Shape::line(pts, preview_stroke));
                                paint_hud_pill(
                                    &painter,
                                    to_screen(geom.label_pos),
                                    &format!("{:.1}°", geom.angle_deg),
                                    theme::BRAND,
                                );
                            }
                        }
                        (Some(ra), Some(rb)) => {
                            let r = (cur_paper[0] - vertex[0])
                                .hypot(cur_paper[1] - vertex[1])
                                .clamp(5.0, 120.0);
                            if let Some(geom) = angular_dim_geometry(*vertex, *ra, *rb, r) {
                                let w0 = witness_segment(*ra, geom.arc_start);
                                let w1 = witness_segment(*rb, geom.arc_end);
                                painter.line_segment(
                                    [to_screen(w0[0]), to_screen(w0[1])],
                                    preview_stroke,
                                );
                                painter.line_segment(
                                    [to_screen(w1[0]), to_screen(w1[1])],
                                    preview_stroke,
                                );
                                let pts: Vec<Pos2> =
                                    geom.arc_points.iter().map(|p| to_screen(*p)).collect();
                                painter.add(egui::Shape::line(pts, preview_stroke));
                                painter.text(
                                    to_screen(geom.label_pos),
                                    egui::Align2::CENTER_CENTER,
                                    format!("{:.1}°", geom.angle_deg),
                                    dim_font,
                                    theme::BRAND,
                                );
                            }
                        }
                    }
                }
                (
                    DrawTool::DimRadial,
                    ToolStep::DimRadial {
                        view_id,
                        center,
                        rim,
                        is_diameter,
                    },
                ) => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == *view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    painter.circle_filled(to_screen(*center), 3.8, Color32::from_rgb(22, 163, 74));
                    let r_pt = rim.unwrap_or(cur_paper);
                    let r = (r_pt[0] - center[0]).hypot(r_pt[1] - center[1]);
                    if r > 0.1 {
                        painter.circle_stroke(
                            to_screen(*center),
                            (r as f32) * zoom,
                            preview_stroke,
                        );
                        let ext = if rim.is_some() {
                            ((cur_paper[0] - center[0]).hypot(cur_paper[1] - center[1]) - r)
                                .clamp(4.0, 80.0)
                        } else {
                            8.0
                        };
                        if let Some(geom) =
                            radial_dim_geometry(*center, r_pt, ext, *is_diameter, scale)
                        {
                            painter.line_segment(
                                [to_screen(geom.line_start), to_screen(geom.line_end)],
                                preview_stroke,
                            );
                            painter.line_segment(
                                [to_screen(geom.line_end), to_screen(geom.shelf_end)],
                                preview_stroke,
                            );
                            let sym = if *is_diameter { "Ø" } else { "R" };
                            paint_hud_pill(
                                &painter,
                                to_screen(geom.line_end) + vec2(0.0, -14.0),
                                &format!("{sym}{:.0}", geom.model_mm),
                                theme::BRAND,
                            );
                        }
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

        // 10b. Floating HUD prompt banner when an interactive creation tool is active.
        if self.drawing_workspace.tool != DrawTool::Select {
            let msg = format!(
                "{}   [Esc to cancel]",
                self.drawing_workspace
                    .tool
                    .prompt(&self.drawing_workspace.step)
            );
            let font = FontId::proportional(12.0);
            let galley = painter.layout_no_wrap(msg, font, Color32::WHITE);
            let pad = vec2(12.0, 6.0);
            let banner_size = galley.size() + pad * 2.0;
            let banner_rect = Rect::from_center_size(
                pos2(rect.center().x, rect.top() + banner_size.y * 0.5 + 10.0),
                banner_size,
            );
            painter.rect_filled(
                banner_rect,
                6.0,
                Color32::from_rgba_unmultiplied(15, 23, 42, 225),
            );
            painter.rect_stroke(
                banner_rect,
                6.0,
                Stroke::new(1.0, theme::BRAND),
                StrokeKind::Inside,
            );
            painter.galley(banner_rect.min + pad, galley, Color32::WHITE);
        }

        // 10c. Floating quick-action bar when a dimension is selected (BIMCraft-style: + Chain, H/V/Align, EQ, Delete).
        if self.drawing_workspace.tool == DrawTool::Select
            && !busy
            && let Some(SheetSelection::Dimension(sel_id)) = self.drawing_workspace.selected.clone()
            && let Some(dim) = canvas.extras.dimensions.iter().find(|d| d.id == sel_id)
        {
            let dim_clone = dim.clone();
            let bar_pos = pos2(rect.center().x - 150.0, rect.top() + 10.0);
            egui::Area::new(egui::Id::unique("dim-quick-bar"))
                .fixed_pos(bar_pos)
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 235))
                        .stroke(Stroke::new(1.0, theme::BRAND))
                        .corner_radius(6.0)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                if dim_clone.orientation.is_linear() {
                                    if ui
                                        .small_button("+ Chain")
                                        .on_hover_text(
                                            "Continue this dimension chain at the same line offset",
                                        )
                                        .clicked()
                                        && let Some(view) =
                                            canvas.views.iter().find(|v| v.id == dim_clone.view_id)
                                    {
                                        let orig = view_origin(view);
                                        let end_pt = [
                                            orig[0] + dim_clone.to_rel_mm[0],
                                            orig[1] + dim_clone.to_rel_mm[1],
                                        ];
                                        self.drawing_workspace.tool = match dim_clone.orientation {
                                            DimOrientation::Horizontal => DrawTool::DimHorizontal,
                                            DimOrientation::Vertical => DrawTool::DimVertical,
                                            _ => DrawTool::DimAligned,
                                        };
                                        self.drawing_workspace.step = ToolStep::DimChain {
                                            view_id: dim_clone.view_id,
                                            points: vec![end_pt],
                                            forced_orient: Some(dim_clone.orientation),
                                            locked_offset: Some(dim_clone.offset_mm),
                                        };
                                    }
                                    for (lbl, o) in [
                                        ("H", DimOrientation::Horizontal),
                                        ("V", DimOrientation::Vertical),
                                        ("Align", DimOrientation::Aligned),
                                    ] {
                                        let active = dim_clone.orientation == o;
                                        if ui.selectable_label(active, lbl).clicked() && !active {
                                            *action = Some(EditorAction::QuickUpdateDimension {
                                                id: dim_clone.id.clone(),
                                                orientation: Some(o),
                                                toggle_eq: false,
                                            });
                                        }
                                    }
                                    let is_eq = dim_clone.override_text.trim() == "EQ";
                                    if ui
                                        .selectable_label(is_eq, "EQ")
                                        .on_hover_text("Toggle EQ equal-spacing label")
                                        .clicked()
                                    {
                                        *action = Some(EditorAction::QuickUpdateDimension {
                                            id: dim_clone.id.clone(),
                                            orientation: None,
                                            toggle_eq: true,
                                        });
                                    }
                                } else if matches!(
                                    dim_clone.orientation,
                                    DimOrientation::Radial | DimOrientation::Diameter
                                ) {
                                    for (lbl, o) in [
                                        ("Ø", DimOrientation::Diameter),
                                        ("R", DimOrientation::Radial),
                                    ] {
                                        let active = dim_clone.orientation == o;
                                        if ui.selectable_label(active, lbl).clicked() && !active {
                                            *action = Some(EditorAction::QuickUpdateDimension {
                                                id: dim_clone.id.clone(),
                                                orientation: Some(o),
                                                toggle_eq: false,
                                            });
                                        }
                                    }
                                }
                                ui.separator();
                                if ui
                                    .small_button("Del")
                                    .on_hover_text("Delete dimension segment (Del)")
                                    .clicked()
                                {
                                    *action =
                                        Some(EditorAction::DeleteDimension(dim_clone.id.clone()));
                                }
                            });
                        });
                });
        }

        // Cursor hint when hovering/dragging movable sheet objects in Select mode.
        if self.drawing_workspace.drag.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if self.drawing_workspace.tool == DrawTool::Select
            && !busy
            && let Some(hover) = response.hover_pos()
        {
            let p = to_paper(hover);
            if hit_test_dimension_anchor(
                canvas,
                self.drawing_workspace.selected.as_ref(),
                p,
                8.5 / f64::from(zoom),
                &view_origin,
            )
            .is_some()
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            } else if hit_test_table(canvas, p).is_some()
                || hit_test_dimension_ref(canvas, p, &view_origin).is_some()
                || hit_test_mark_ref(canvas, p, &view_origin).is_some()
                || hit_test_view(
                    canvas,
                    self.drawing_workspace.selected.as_ref(),
                    p,
                    &view_origin,
                )
                .is_some()
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            }
        }

        // 11. Direct manipulation drag: Pan, Dim Anchor Retarget, Table, Dimension offset, Mark, or View!
        let pan_button = ui.input(|i| i.pointer.middle_down() || i.pointer.secondary_down());
        if response.drag_started() {
            if let Some(pointer) = response.interact_pointer_pos() {
                if pan_button {
                    self.drawing_workspace.drag = Some(CanvasDrag::Pan {
                        last_screen: pointer,
                    });
                } else if self.drawing_workspace.tool == DrawTool::Select && !busy {
                    let p = to_paper(pointer);
                    if let Some((dim_id, view_id, is_end)) = hit_test_dimension_anchor(
                        canvas,
                        self.drawing_workspace.selected.as_ref(),
                        p,
                        8.5 / f64::from(zoom),
                        &view_origin,
                    ) {
                        self.drawing_workspace.drag = Some(CanvasDrag::MoveDimAnchor {
                            id: dim_id,
                            view_id,
                            is_end,
                        });
                    } else if let Some(tbl) = hit_test_table(canvas, p) {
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
                            view_id: dim.view_id,
                            a_paper: [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]],
                            b_paper: [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]],
                            vertex_paper: dim
                                .vertex_rel_mm
                                .map(|v| [orig[0] + v[0], orig[1] + v[1]]),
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
                    } else if let Some(v) = hit_test_view(
                        canvas,
                        self.drawing_workspace.selected.as_ref(),
                        p,
                        &view_origin,
                    ) {
                        self.drawing_workspace.selected = Some(SheetSelection::View(v.id));
                        if !canvas.extras.status.locked {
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
                    view_id,
                    a_paper,
                    b_paper,
                    vertex_paper,
                    orientation,
                }) => {
                    let cur = to_paper(pointer);
                    let mut off = match orientation {
                        DimOrientation::Angular => {
                            let v = vertex_paper.unwrap_or(*a_paper);
                            (cur[0] - v[0]).hypot(cur[1] - v[1]).clamp(4.0, 150.0)
                        }
                        DimOrientation::Radial | DimOrientation::Diameter => {
                            let r = (b_paper[0] - a_paper[0]).hypot(b_paper[1] - a_paper[1]);
                            ((cur[0] - a_paper[0]).hypot(cur[1] - a_paper[1]) - r).clamp(3.0, 100.0)
                        }
                        _ => compute_dim_offset(*a_paper, *b_paper, cur, *orientation),
                    };
                    // Snap linear dimension lines to sibling dimensions in the same view so chains align!
                    if orientation.is_linear()
                        && let Some(view) = canvas.views.iter().find(|v| v.id == *view_id)
                        && let Some((cur_la, cur_lb, _)) =
                            dimension_geometry(*a_paper, *b_paper, *orientation, off, 1.0)
                    {
                        let orig = view_origin(view);
                        for other in &canvas.extras.dimensions {
                            if other.id == *id
                                || other.view_id != *view_id
                                || other.orientation != *orientation
                            {
                                continue;
                            }
                            let oa = [
                                orig[0] + other.from_rel_mm[0],
                                orig[1] + other.from_rel_mm[1],
                            ];
                            let ob = [orig[0] + other.to_rel_mm[0], orig[1] + other.to_rel_mm[1]];
                            if let Some((ola, olb, _)) =
                                dimension_geometry(oa, ob, other.orientation, other.offset_mm, 1.0)
                            {
                                match orientation {
                                    DimOrientation::Horizontal
                                        if (cur_la[1] - ola[1]).abs() <= 2.5 =>
                                    {
                                        let base_y = if ola[1] >= 0.5 * (a_paper[1] + b_paper[1]) {
                                            a_paper[1].max(b_paper[1])
                                        } else {
                                            a_paper[1].min(b_paper[1])
                                        };
                                        off = ola[1] - base_y;
                                        let x0 = cur_la[0].min(cur_lb[0]).min(ola[0]).min(olb[0]);
                                        let x1 = cur_la[0].max(cur_lb[0]).max(ola[0]).max(olb[0]);
                                        painter.line_segment(
                                            [to_screen([x0, ola[1]]), to_screen([x1, ola[1]])],
                                            Stroke::new(0.9, Color32::from_rgb(59, 130, 246)),
                                        );
                                        break;
                                    }
                                    DimOrientation::Vertical
                                        if (cur_la[0] - ola[0]).abs() <= 2.5 =>
                                    {
                                        let base_x = if ola[0] >= 0.5 * (a_paper[0] + b_paper[0]) {
                                            a_paper[0].max(b_paper[0])
                                        } else {
                                            a_paper[0].min(b_paper[0])
                                        };
                                        off = ola[0] - base_x;
                                        let y0 = cur_la[1].min(cur_lb[1]).min(ola[1]).min(olb[1]);
                                        let y1 = cur_la[1].max(cur_lb[1]).max(ola[1]).max(olb[1]);
                                        painter.line_segment(
                                            [to_screen([ola[0], y0]), to_screen([ola[0], y1])],
                                            Stroke::new(0.9, Color32::from_rgb(59, 130, 246)),
                                        );
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    off = (off * 10.0).round() / 10.0;
                    self.drawing_workspace.pending_dim_offset = Some((id.clone(), off));
                }
                Some(CanvasDrag::MoveDimAnchor {
                    id,
                    view_id,
                    is_end,
                }) => {
                    let target = snapped_hover
                        .map(|(_, p)| p)
                        .unwrap_or_else(|| to_paper(pointer));
                    if let Some(view) = canvas.views.iter().find(|v| v.id == *view_id) {
                        let orig = view_origin(view);
                        let rel = [
                            ((target[0] - orig[0]) * 10.0).round() / 10.0,
                            ((target[1] - orig[1]) * 10.0).round() / 10.0,
                        ];
                        self.drawing_workspace.pending_dim_anchor =
                            Some((id.clone(), *is_end, rel));
                    }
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
                Some(CanvasDrag::MoveDimAnchor { id, is_end, .. }) => {
                    if let Some((_, _, new_rel_mm)) =
                        self.drawing_workspace.pending_dim_anchor.take()
                    {
                        *action = Some(EditorAction::RetargetDimensionAnchor {
                            id,
                            is_end,
                            new_rel_mm,
                        });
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
            let shift_held = ui.input(|i| i.modifiers.shift);
            self.handle_canvas_click(
                canvas,
                hit_view,
                click_paper,
                snap_hit.is_some(),
                shift_held,
                &snap_circles,
                &view_origin,
                action,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_canvas_click(
        &mut self,
        canvas: &DrawingCanvas,
        hit_view: Option<DrawingViewId>,
        click_paper: [f64; 2],
        has_snap: bool,
        shift_held: bool,
        snap_circles: &[SnapCircle],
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
                } else if let Some(v) =
                    hit_test_view(canvas, ws.selected.as_ref(), click_paper, view_origin)
                {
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
                    model_view_id: ws.new_view_model_view,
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
                    let b = if shift_held {
                        snap_hv(a, click_paper)
                    } else {
                        click_paper
                    };
                    let dx = b[0] - a[0];
                    let dy = b[1] - a[1];
                    if dx.hypot(dy) < 2.0 {
                        ws.note =
                            Some(Err("Pick a second point further along the cut line.".into()));
                        return;
                    }
                    let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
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
                    ws.step = ToolStep::SectionDepth1 {
                        parent_view_id: parent_id,
                        a_paper_mm: a,
                        b_paper_mm: b,
                        plane: sec_plane.to_owned(),
                        cut_mm: cut_mm.round(),
                    };
                }
                ToolStep::SectionDepth1 {
                    parent_view_id,
                    a_paper_mm,
                    b_paper_mm,
                    plane,
                    cut_mm,
                } => {
                    let Some(parent) = canvas.views.iter().find(|v| v.id == parent_view_id) else {
                        ws.step = ToolStep::Idle;
                        return;
                    };
                    let (arrow_side, dist_paper) =
                        section_signed_depth(a_paper_mm, b_paper_mm, click_paper);
                    let dx = b_paper_mm[0] - a_paper_mm[0];
                    let dy = b_paper_mm[1] - a_paper_mm[1];
                    let len = dx.hypot(dy).max(1e-6);
                    let nx = -(dy / len) * arrow_side;
                    let ny = (dx / len) * arrow_side;
                    let vertical_cut = dy.abs() >= dx.abs();
                    // Determine whether the chosen viewing arrow points along +axis or -axis in 3D!
                    let positive = if vertical_cut { nx >= 0.0 } else { ny >= 0.0 };
                    let side = if positive { "positive" } else { "negative" };
                    let depth_forward_mm = (dist_paper.abs() * parent.scale_denominator).round();
                    ws.step = ToolStep::SectionDepth2 {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        plane,
                        cut_mm,
                        side: side.to_owned(),
                        arrow_side,
                        depth_forward_mm,
                    };
                }
                ToolStep::SectionDepth2 {
                    parent_view_id,
                    a_paper_mm,
                    b_paper_mm,
                    plane,
                    cut_mm,
                    side,
                    arrow_side,
                    depth_forward_mm,
                } => {
                    let scale = canvas
                        .views
                        .iter()
                        .find(|v| v.id == parent_view_id)
                        .map_or(1.0, |v| v.scale_denominator);
                    let (cur_side, dist_paper) =
                        section_signed_depth(a_paper_mm, b_paper_mm, click_paper);
                    let depth_behind_mm = if cur_side * arrow_side < 0.0 {
                        (dist_paper.abs() * scale).round()
                    } else {
                        0.0
                    };
                    ws.step = ToolStep::SectionPlace {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        plane,
                        cut_mm,
                        side,
                        arrow_side,
                        depth_forward_mm: (depth_forward_mm > 1.0).then_some(depth_forward_mm),
                        depth_behind_mm,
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
                    depth_forward_mm,
                    depth_behind_mm,
                } => {
                    *action = Some(EditorAction::AddSection {
                        parent_view_id,
                        a_paper_mm,
                        b_paper_mm,
                        plane,
                        cut_mm,
                        side,
                        arrow_side,
                        depth_forward_mm,
                        depth_behind_mm,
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
                let default_forced = match ws.tool {
                    DrawTool::DimHorizontal => Some(DimOrientation::Horizontal),
                    DrawTool::DimVertical => Some(DimOrientation::Vertical),
                    _ => None,
                };
                match ws.step.clone() {
                    ToolStep::Idle => {
                        if let Some(vid) = hit_view {
                            ws.step = ToolStep::DimChain {
                                view_id: vid,
                                points: vec![click_paper],
                                forced_orient: default_forced,
                                locked_offset: None,
                            };
                        } else {
                            ws.note = Some(Err("Click a reference inside a drawing view.".into()));
                        }
                    }
                    ToolStep::DimChain {
                        view_id,
                        mut points,
                        forced_orient,
                        locked_offset,
                    } => {
                        if points.len() < 2 {
                            let same = points.iter().any(|p| {
                                (click_paper[0] - p[0]).hypot(click_paper[1] - p[1]) < 0.2
                            });
                            if same {
                                ws.note = Some(Err("Pick a distinct second reference.".into()));
                                return;
                            }
                            points.push(click_paper);
                            // When continuing an existing dimension with a locked offset, allow
                            // chaining more points or clicking empty space to place immediately.
                            ws.step = ToolStep::DimChain {
                                view_id,
                                points,
                                forced_orient,
                                locked_offset,
                            };
                        } else {
                            // If clicking a new distinct snapped reference inside the same view,
                            // extend the chain; otherwise (empty space click) place all segments!
                            let distinct = points.iter().all(|p| {
                                (click_paper[0] - p[0]).hypot(click_paper[1] - p[1]) >= 0.4
                            });
                            if has_snap && hit_view == Some(view_id) && distinct {
                                points.push(click_paper);
                                ws.step = ToolStep::DimChain {
                                    view_id,
                                    points,
                                    forced_orient,
                                    locked_offset,
                                };
                            } else {
                                let orient = resolve_chain_orientation(
                                    ws.tool,
                                    forced_orient,
                                    &points,
                                    click_paper,
                                );
                                let (segments, offset_mm) = build_chain_segments(
                                    &points,
                                    click_paper,
                                    orient,
                                    locked_offset,
                                );
                                if !segments.is_empty() {
                                    *action = Some(EditorAction::AddDimensionChain {
                                        view_id,
                                        segments,
                                        orientation: orient,
                                        offset_mm,
                                    });
                                }
                                ws.step = ToolStep::Idle;
                            }
                        }
                    }
                    _ => ws.step = ToolStep::Idle,
                }
            }
            DrawTool::DimAngular => match ws.step.clone() {
                ToolStep::Idle => {
                    if let Some(vid) = hit_view {
                        ws.step = ToolStep::DimAngular {
                            view_id: vid,
                            vertex: click_paper,
                            ray_a: None,
                            ray_b: None,
                        };
                    } else {
                        ws.note = Some(Err("Click an angle vertex inside a drawing view.".into()));
                    }
                }
                ToolStep::DimAngular {
                    view_id,
                    vertex,
                    ray_a: None,
                    ..
                } => {
                    if (click_paper[0] - vertex[0]).hypot(click_paper[1] - vertex[1]) < 0.2 {
                        return;
                    }
                    ws.step = ToolStep::DimAngular {
                        view_id,
                        vertex,
                        ray_a: Some(click_paper),
                        ray_b: None,
                    };
                }
                ToolStep::DimAngular {
                    view_id,
                    vertex,
                    ray_a: Some(ra),
                    ray_b: None,
                } => {
                    if (click_paper[0] - vertex[0]).hypot(click_paper[1] - vertex[1]) < 0.2 {
                        return;
                    }
                    ws.step = ToolStep::DimAngular {
                        view_id,
                        vertex,
                        ray_a: Some(ra),
                        ray_b: Some(click_paper),
                    };
                }
                ToolStep::DimAngular {
                    view_id,
                    vertex,
                    ray_a: Some(ra),
                    ray_b: Some(rb),
                } => {
                    let r = ((click_paper[0] - vertex[0]).hypot(click_paper[1] - vertex[1]) * 10.0)
                        .round()
                        / 10.0;
                    *action = Some(EditorAction::AddAngularDimension {
                        view_id,
                        vertex_paper_mm: vertex,
                        a_paper_mm: ra,
                        b_paper_mm: rb,
                        radius_mm: r.clamp(4.0, 150.0),
                    });
                    ws.step = ToolStep::Idle;
                }
                _ => ws.step = ToolStep::Idle,
            },
            DrawTool::DimRadial => match ws.step.clone() {
                ToolStep::Idle => {
                    if let Some(vid) = hit_view {
                        // 1-click bolt-hole shortcut: if clicking on a detected hole centre,
                        // pre-fill both centre and rim so the next click places the leader!
                        if let Some(circle) = snap_circles.iter().find(|c| {
                            c.view_id == vid
                                && (c.center[0] - click_paper[0])
                                    .hypot(c.center[1] - click_paper[1])
                                    <= 0.8
                        }) {
                            let rim = [
                                circle.center[0] + circle.radius * 0.707,
                                circle.center[1] + circle.radius * 0.707,
                            ];
                            ws.step = ToolStep::DimRadial {
                                view_id: vid,
                                center: circle.center,
                                rim: Some(rim),
                                is_diameter: true,
                            };
                        } else {
                            ws.step = ToolStep::DimRadial {
                                view_id: vid,
                                center: click_paper,
                                rim: None,
                                is_diameter: true,
                            };
                        }
                    } else {
                        ws.note = Some(Err("Click a circle centre inside a drawing view.".into()));
                    }
                }
                ToolStep::DimRadial {
                    view_id,
                    center,
                    rim: None,
                    is_diameter,
                } => {
                    if (click_paper[0] - center[0]).hypot(click_paper[1] - center[1]) < 0.15 {
                        return;
                    }
                    ws.step = ToolStep::DimRadial {
                        view_id,
                        center,
                        rim: Some(click_paper),
                        is_diameter,
                    };
                }
                ToolStep::DimRadial {
                    view_id,
                    center,
                    rim: Some(rim),
                    is_diameter,
                } => {
                    let r = (rim[0] - center[0]).hypot(rim[1] - center[1]);
                    // Aim the leader towards the placement click while preserving exact radius.
                    let dx = click_paper[0] - center[0];
                    let dy = click_paper[1] - center[1];
                    let dist = dx.hypot(dy);
                    let final_rim = if dist > 0.2 {
                        [center[0] + (dx / dist) * r, center[1] + (dy / dist) * r]
                    } else {
                        rim
                    };
                    let offset_mm = (((dist - r).clamp(4.0, 80.0)) * 10.0).round() / 10.0;
                    *action = Some(EditorAction::AddRadialDimension {
                        view_id,
                        center_paper_mm: center,
                        rim_paper_mm: final_rim,
                        is_diameter,
                        offset_mm,
                    });
                    ws.step = ToolStep::Idle;
                }
                _ => ws.step = ToolStep::Idle,
            },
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
                    center_at_origin: false,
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
                    center_at_origin: false,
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

        // Guard against edits when the drawing is locked (still allow unlock, export & colour view).
        let allowed_when_locked = matches!(
            action,
            EditorAction::Export(_)
                | EditorAction::CycleColorMode
                | EditorAction::SetColorMode(_)
                | EditorAction::SetStatusFlags(_)
        );
        if canvas.extras.status.locked && !allowed_when_locked {
            self.drawing_workspace.note = Some(Err(
                "Drawing is locked — clear the Locked flag in Status flags to edit.".into(),
            ));
            return;
        }

        match action {
            EditorAction::Refresh => self.refresh_open_drawing(dir, expected),
            EditorAction::Publish => self.commit_publish(dir, expected),
            EditorAction::Export(fmt) => self.export_open_drawing(fmt),
            EditorAction::ToggleLandscape(landscape) => {
                let mut extras = canvas.extras.clone();
                extras.landscape = landscape;
                self.drawing_workspace.sheet_landscape = landscape;
                self.drawing_workspace.fit_next = true;
                self.commit_extras(
                    dir,
                    extras,
                    false,
                    if landscape {
                        "Sheet orientation: Landscape."
                    } else {
                        "Sheet orientation: Portrait."
                    },
                );
            }
            EditorAction::CycleColorMode => {
                let mut extras = canvas.extras.clone();
                extras.color_mode = extras.color_mode.next();
                self.commit_extras(dir, extras, false, "Drawing colour mode updated.");
            }
            EditorAction::SetColorMode(mode) => {
                let mut extras = canvas.extras.clone();
                extras.color_mode = mode;
                self.commit_extras(dir, extras, false, "Drawing colour mode updated.");
            }
            EditorAction::ToggleViewFrames(show) => {
                let mut extras = canvas.extras.clone();
                extras.show_view_frames = show;
                self.commit_extras(dir, extras, false, "View frames updated.");
            }
            EditorAction::SetStatusFlags(flags) => {
                let mut extras = canvas.extras.clone();
                extras.status = flags;
                self.commit_extras(dir, extras, false, "Drawing status flags saved.");
            }
            EditorAction::ToggleDefaultGrids(show) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings.show_grids = show;
                for cfg in extras.view_settings.values_mut() {
                    cfg.show_grids = show;
                }
                self.commit_extras(dir, extras, false, "Grid visibility updated.");
            }
            EditorAction::ToggleDefaultHiddenLines(show) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings.show_hidden_lines = show;
                extras.default_view_settings.lines.hidden_lines.visible = show;
                extras.default_view_settings.lines.own_hidden_lines.visible = show;
                for cfg in extras.view_settings.values_mut() {
                    cfg.show_hidden_lines = show;
                    cfg.lines.hidden_lines.visible = show;
                    cfg.lines.own_hidden_lines.visible = show;
                }
                self.commit_extras(dir, extras, false, "Hidden lines visibility updated.");
            }
            EditorAction::ToggleDefaultFilletLines(show) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings.lines.show_fillet_lines = show;
                for cfg in extras.view_settings.values_mut() {
                    cfg.lines.show_fillet_lines = show;
                }
                self.commit_extras(dir, extras, false, "Fillet / radius lines updated.");
            }
            EditorAction::ToggleLineKind { which, visible } => {
                let mut extras = canvas.extras.clone();
                let apply = |cfg: &mut ViewDisplaySettings| match which {
                    0 => cfg.lines.visible_lines.visible = visible,
                    1 => cfg.lines.hidden_lines.visible = visible,
                    2 => cfg.lines.own_hidden_lines.visible = visible,
                    3 => {
                        cfg.lines.reference_lines.visible = visible;
                        cfg.show_center_lines = visible;
                    }
                    _ => {}
                };
                apply(&mut extras.default_view_settings);
                for cfg in extras.view_settings.values_mut() {
                    apply(cfg);
                }
                self.commit_extras(dir, extras, false, "Part line visibility updated.");
            }
            EditorAction::ToggleDefaultGridDims(show) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings.auto_dims.grid_dimensions = show;
                for cfg in extras.view_settings.values_mut() {
                    cfg.auto_dims.grid_dimensions = show;
                }
                extras
                    .dimensions
                    .retain(|d| !d.id.starts_with("auto-grid-"));
                if show {
                    for view in &canvas.views {
                        let cfg = extras.settings_for_view(view.id);
                        extras
                            .dimensions
                            .extend(generate_auto_dimensions(view, &cfg, true, false));
                    }
                }
                self.commit_extras(dir, extras, false, "Grid dimensions updated.");
            }
            EditorAction::ToggleDefaultOverallDims(show) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings.auto_dims.overall_dimensions = show;
                for cfg in extras.view_settings.values_mut() {
                    cfg.auto_dims.overall_dimensions = show;
                }
                extras
                    .dimensions
                    .retain(|d| !d.id.starts_with("auto-overall-"));
                if show {
                    for view in &canvas.views {
                        let cfg = extras.settings_for_view(view.id);
                        extras
                            .dimensions
                            .extend(generate_auto_dimensions(view, &cfg, false, true));
                    }
                }
                self.commit_extras(dir, extras, false, "Overall dimensions updated.");
            }
            EditorAction::ApplyDefaultViewSettings(clear_overrides) => {
                let mut extras = canvas.extras.clone();
                extras.default_view_settings = self.drawing_workspace.default_view_edit.clone();
                extras.show_auto_marks = extras.default_view_settings.auto_marks.enabled;
                if clear_overrides {
                    extras.view_settings.clear();
                }
                self.commit_extras(
                    dir,
                    extras,
                    false,
                    if clear_overrides {
                        "View defaults applied to all views."
                    } else {
                        "Drawing view defaults saved."
                    },
                );
            }
            EditorAction::AddRevision => {
                let mut extras = canvas.extras.clone();
                let mark = self.drawing_workspace.rev_mark.trim().to_owned();
                let desc = self.drawing_workspace.rev_desc.trim().to_owned();
                if mark.is_empty() && desc.is_empty() {
                    return;
                }
                extras.revisions.push(DrawingRevision {
                    mark: if mark.is_empty() {
                        extras.revisions.len().to_string()
                    } else {
                        mark
                    },
                    date: self.drawing_workspace.rev_date.trim().to_owned(),
                    author: self.drawing_workspace.rev_author.trim().to_owned(),
                    description: desc,
                });
                self.commit_extras(dir, extras, false, "Revision added.");
            }
            EditorAction::DeleteRevision(idx) => {
                let mut extras = canvas.extras.clone();
                if idx < extras.revisions.len() {
                    extras.revisions.remove(idx);
                    self.commit_extras(dir, extras, false, "Revision removed.");
                }
            }
            EditorAction::ArrangeViews => {
                let ([sheet_w, sheet_h], inset) = sheet_dims(&canvas);
                let table_reserve = canvas
                    .extras
                    .tables
                    .iter()
                    .filter(|t| t.origin_mm[0] > sheet_w * 0.45)
                    .map(|t| t.total_width_mm() + 6.0)
                    .fold(0.0_f64, f64::max);
                let free_left = inset + 12.0;
                let free_right = (sheet_w - inset - table_reserve - 10.0).max(free_left + 40.0);
                let free_bottom = inset + TITLE_BLOCK_HEIGHT_MM + 12.0;
                let free_top = (sheet_h - inset - 12.0).max(free_bottom + 40.0);

                let free_views: Vec<&CanvasView> = canvas
                    .views
                    .iter()
                    .filter(|v| !canvas.extras.settings_for_view(v.id).place_fixed)
                    .collect();
                if free_views.is_empty() {
                    self.drawing_workspace.note =
                        Some(Ok("All views are fixed; nothing to arrange.".into()));
                    return;
                }
                let cols = if free_views.len() <= 1 {
                    1
                } else if free_views.len() <= 4 {
                    2
                } else {
                    3
                };
                let rows = free_views.len().div_ceil(cols);
                let cell_w = (free_right - free_left) / cols as f64;
                let cell_h = (free_top - free_bottom) / rows as f64;

                let mut extras = canvas.extras.clone();
                let (mut placed_views, mut sections, mut details) = current_views();
                let mut touched_doc_views = false;

                for (i, view) in free_views.iter().enumerate() {
                    let col = i % cols;
                    let row = i / cols;
                    let cx = free_left + (col as f64 + 0.5) * cell_w;
                    let cy = free_top - (row as f64 + 0.5) * cell_h;
                    let new_origin = match view.bounds_mm {
                        Some([lx, ly, hx, hy]) => {
                            let cur_mid = [0.5 * (lx + hx), 0.5 * (ly + hy)];
                            [
                                ((view.origin[0] + cx - cur_mid[0]) * 10.0).round() / 10.0,
                                ((view.origin[1] + cy - cur_mid[1]) * 10.0).round() / 10.0,
                            ]
                        }
                        None => [(cx * 10.0).round() / 10.0, (cy * 10.0).round() / 10.0],
                    };
                    if view.kind == CanvasViewKind::Primary {
                        extras.primary_origin_override = Some(new_origin);
                    } else {
                        touched_doc_views = true;
                        for v in &mut placed_views {
                            if v.id == Some(view.id) {
                                v.origin = new_origin;
                            }
                        }
                        for s in &mut sections {
                            if s.id == Some(view.id) {
                                s.origin = new_origin;
                            }
                        }
                        for d in &mut details {
                            if d.id == Some(view.id) {
                                d.origin = new_origin;
                            }
                        }
                    }
                }
                if touched_doc_views {
                    self.commit_views_and_extras(
                        dir,
                        expected,
                        placed_views,
                        sections,
                        details,
                        Some(extras),
                        "Views arranged.",
                    );
                } else {
                    self.commit_extras(dir, extras, false, "Primary view centred on sheet.");
                }
            }
            EditorAction::ApplyViewSettings(view_id) => {
                let Some(view) = canvas.views.iter().find(|v| v.id == view_id) else {
                    return;
                };
                let scale = self
                    .drawing_workspace
                    .view_edit_scale
                    .trim()
                    .trim_start_matches("1:")
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s >= 1.0 && *s <= 10_000.0)
                    .unwrap_or(view.scale_denominator);
                let ox = self
                    .drawing_workspace
                    .view_edit_ox
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(view.origin[0]);
                let oy = self
                    .drawing_workspace
                    .view_edit_oy
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(view.origin[1]);
                let title = self.drawing_workspace.view_edit_title.trim().to_owned();
                let plane = self.drawing_workspace.view_edit_plane.clone();
                let mut cfg = self.drawing_workspace.view_edit_cfg.clone();
                let mut cut_mm_opt: Option<f64> = None;
                let mut cut_side_opt: Option<String> = None;
                if view.kind == CanvasViewKind::Section {
                    if let Ok(c) = self
                        .drawing_workspace
                        .view_edit_cut_mm
                        .trim()
                        .parse::<f64>()
                        && c.is_finite()
                    {
                        cut_mm_opt = Some(c);
                    }
                    let side_tok = if self.drawing_workspace.view_edit_cut_side == "negative" {
                        "negative"
                    } else {
                        "positive"
                    };
                    cut_side_opt = Some(side_tok.to_owned());
                    cfg.section_depth_forward_mm = self
                        .drawing_workspace
                        .view_edit_depth_fwd
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|d| d.is_finite() && *d > 0.0);
                    cfg.section_depth_behind_mm = self
                        .drawing_workspace
                        .view_edit_depth_bwd
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|d| d.is_finite() && *d >= 0.0)
                        .unwrap_or(0.0);
                }

                let mut extras = canvas.extras.clone();
                let short_vid = view_id.to_string();
                let short = short_vid.get(..8).unwrap_or(&short_vid);
                extras.dimensions.retain(|d| {
                    !(d.view_id == view_id
                        && (d.id.starts_with(&format!("auto-grid-h-{short}"))
                            || d.id.starts_with(&format!("auto-grid-v-{short}"))
                            || d.id.starts_with(&format!("auto-overall-h-{short}"))
                            || d.id.starts_with(&format!("auto-overall-v-{short}"))))
                });
                extras.dimensions.extend(generate_auto_dimensions(
                    view,
                    &cfg,
                    cfg.auto_dims.grid_dimensions,
                    cfg.auto_dims.overall_dimensions,
                ));
                if view.kind == CanvasViewKind::Section {
                    let prev_side = view.cut_side.as_deref().unwrap_or("positive");
                    let new_side = cut_side_opt.as_deref().unwrap_or(prev_side);
                    for callout in &mut extras.section_callouts {
                        if callout.section_id == view_id {
                            if new_side != prev_side {
                                callout.arrow_side = -callout.arrow_side;
                            }
                            callout.depth_forward_mm = cfg.section_depth_forward_mm;
                            callout.depth_behind_mm = cfg.section_depth_behind_mm;
                        }
                    }
                }
                extras.set_view_settings(view_id, cfg);

                if view.kind == CanvasViewKind::Primary {
                    extras.primary_origin_override = Some([ox, oy]);
                    extras.primary_scale_override = Some(scale);
                    extras.primary_plane_override = Some(plane);
                    extras.primary_title_override = (!title.is_empty()).then_some(title);
                    self.commit_extras(dir, extras, false, "Primary view properties applied.");
                } else {
                    let (mut views, mut sections, mut details) = current_views();
                    for v in &mut views {
                        if v.id == Some(view_id) {
                            v.plane = plane.clone();
                            v.scale_denominator = scale;
                            v.origin = [ox, oy];
                            v.title = (!title.is_empty()).then_some(title.clone());
                        }
                    }
                    for s in &mut sections {
                        if s.id == Some(view_id) {
                            s.scale_denominator = scale;
                            s.origin = [ox, oy];
                            s.title = (!title.is_empty()).then_some(title.clone());
                            if let Some(c) = cut_mm_opt {
                                s.cut_mm = c;
                            }
                            if let Some(side) = &cut_side_opt {
                                s.side = side.clone();
                            }
                        }
                    }
                    for d in &mut details {
                        if d.id == Some(view_id) {
                            d.scale_denominator = scale;
                            d.origin = [ox, oy];
                            d.title = (!title.is_empty()).then_some(title.clone());
                        }
                    }
                    self.commit_views_and_extras(
                        dir,
                        expected,
                        views,
                        sections,
                        details,
                        Some(extras),
                        "View properties applied.",
                    );
                }
            }
            EditorAction::ResetViewDefaults(view_id) => {
                let mut extras = canvas.extras.clone();
                extras.view_settings.remove(&view_id.to_string());
                self.drawing_workspace.view_edit_id = None;
                self.commit_extras(dir, extras, false, "View reset to drawing defaults.");
            }
            EditorAction::AddAllMarks(target_view) => {
                let view = target_view
                    .and_then(|vid| canvas.views.iter().find(|v| v.id == vid))
                    .or_else(|| match self.drawing_workspace.selected {
                        Some(SheetSelection::View(vid)) => {
                            canvas.views.iter().find(|v| v.id == vid)
                        }
                        _ => canvas.views.first(),
                    });
                let Some(view) = view else {
                    return;
                };
                let cfg = canvas.extras.settings_for_view(view.id);
                let mut extras = canvas.extras.clone();
                let mut added = 0usize;
                for part in &canvas.parts {
                    let already = extras
                        .marks
                        .iter()
                        .any(|m| m.view_id == view.id && m.element_id == Some(part.id));
                    if already {
                        continue;
                    }
                    let mut lo = [f64::INFINITY; 2];
                    let mut hi = [f64::NEG_INFINITY; 2];
                    for edge in &view.edges {
                        if edge.element_id == part.id {
                            for p in edge.paper_mm {
                                lo[0] = lo[0].min(p[0]);
                                lo[1] = lo[1].min(p[1]);
                                hi[0] = hi[0].max(p[0]);
                                hi[1] = hi[1].max(p[1]);
                            }
                        }
                    }
                    if !lo[0].is_finite() {
                        continue;
                    }
                    let anchor = [0.5 * (lo[0] + hi[0]), 0.5 * (lo[1] + hi[1])];
                    let text_pos = [anchor[0] + 6.0, hi[1] + 5.0 + (added % 3) as f64 * 4.5];
                    let text = format_part_mark_elements(part, &cfg.auto_marks.elements);
                    if text.is_empty() {
                        continue;
                    }
                    extras.marks.push(DrawingMark {
                        id: format!("mrk-{}", extras.marks.len() + 1),
                        view_id: view.id,
                        element_id: Some(part.id),
                        anchor_rel_mm: [anchor[0] - view.origin[0], anchor[1] - view.origin[1]],
                        text_rel_mm: [text_pos[0] - view.origin[0], text_pos[1] - view.origin[1]],
                        text,
                        text_height_mm: cfg.auto_marks.text_height_mm.clamp(2.0, 6.0),
                        frame: self.drawing_workspace.mark_frame,
                        leader: self.drawing_workspace.mark_leader,
                        background_opaque: true,
                    });
                    added += 1;
                    if extras.marks.len() >= 250 {
                        break;
                    }
                }
                if added > 0 {
                    self.commit_extras(dir, extras, false, "Part marks created for view.");
                } else {
                    self.drawing_workspace.note = Some(Ok(
                        "All parts in this view already have leader marks.".into(),
                    ));
                }
            }
            EditorAction::ApplyDimensionProps(dim_id) => {
                let mut extras = canvas.extras.clone();
                if let Some(dim) = extras.dimensions.iter_mut().find(|d| d.id == dim_id) {
                    dim.orientation = self.drawing_workspace.dim_edit_orient;
                    dim.arrow_style = self.drawing_workspace.dim_edit_arrow;
                    dim.units = self.drawing_workspace.dim_edit_units;
                    dim.decimal_places = self.drawing_workspace.dim_edit_decimals;
                    if let Ok(h) = self.drawing_workspace.dim_edit_text_h.trim().parse::<f64>()
                        && h.is_finite()
                    {
                        dim.text_height_mm = h.clamp(1.6, 8.0);
                    }
                    dim.text_placement = self.drawing_workspace.dim_edit_placement;
                    dim.show_value = self.drawing_workspace.dim_edit_show_val;
                    dim.prefix = self.drawing_workspace.dim_edit_prefix.clone();
                    dim.suffix = self.drawing_workspace.dim_edit_suffix.clone();
                    dim.override_text = self.drawing_workspace.dim_edit_override.clone();
                    if let Ok(off) = self.drawing_workspace.dim_edit_offset.trim().parse::<f64>()
                        && off.is_finite()
                    {
                        dim.offset_mm = off;
                    }
                    dim.fixed = self.drawing_workspace.dim_edit_fixed;
                    self.commit_extras(dir, extras, false, "Dimension properties updated.");
                }
            }
            EditorAction::ApplyMarkProps(mark_id) => {
                let mut extras = canvas.extras.clone();
                if let Some(mark) = extras.marks.iter_mut().find(|m| m.id == mark_id) {
                    mark.text = self.drawing_workspace.mark_edit_text.clone();
                    mark.frame = self.drawing_workspace.mark_edit_frame;
                    mark.leader = self.drawing_workspace.mark_edit_leader;
                    if let Ok(h) = self
                        .drawing_workspace
                        .mark_edit_text_h
                        .trim()
                        .parse::<f64>()
                        && h.is_finite()
                    {
                        mark.text_height_mm = h.clamp(1.8, 10.0);
                    }
                    mark.background_opaque = self.drawing_workspace.mark_edit_opaque;
                    self.commit_extras(dir, extras, false, "Part mark updated.");
                }
            }
            EditorAction::ApplyTableProps(table_id) => {
                let mut extras = canvas.extras.clone();
                let mut refresh = false;
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == table_id) {
                    tbl.title = self.drawing_workspace.table_edit_title.clone();
                    if tbl.scope != self.drawing_workspace.table_edit_scope {
                        tbl.scope = self.drawing_workspace.table_edit_scope;
                        refresh = true;
                    }
                    if let Ok(h) = self
                        .drawing_workspace
                        .table_edit_text_h
                        .trim()
                        .parse::<f64>()
                        && h.is_finite()
                    {
                        tbl.text_height_mm = h.clamp(1.6, 6.0);
                    }
                    if let Ok(rh) = self
                        .drawing_workspace
                        .table_edit_row_h
                        .trim()
                        .parse::<f64>()
                        && rh.is_finite()
                    {
                        tbl.row_height_mm = rh.clamp(3.0, 14.0);
                    }
                    tbl.show_title = self.drawing_workspace.table_edit_show_title;
                    self.commit_extras(dir, extras, refresh, "Table properties updated.");
                }
            }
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
                if id == canvas.head.primary.id {
                    let mut extras = canvas.extras.clone();
                    extras.primary_origin_override = Some(origin);
                    self.commit_extras(dir, extras, false, "Primary view moved.");
                } else {
                    // Single-call save avoids two-process deadline issues and moves views/sections
                    // cleanly in one worker round-trip!
                    let (mut views, mut sections, mut details) = current_views();
                    for v in &mut views {
                        if v.id == Some(id) {
                            v.origin = origin;
                        }
                    }
                    for s in &mut sections {
                        if s.id == Some(id) {
                            s.origin = origin;
                        }
                    }
                    for d in &mut details {
                        if d.id == Some(id) {
                            d.origin = origin;
                        }
                    }
                    self.commit_views_and_extras(
                        dir,
                        expected,
                        views,
                        sections,
                        details,
                        None,
                        "View moved.",
                    );
                }
            }
            EditorAction::MoveTable(id, origin) => {
                let mut extras = canvas.extras.clone();
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == id) {
                    tbl.origin_mm = origin;
                    self.commit_extras(dir, extras, false, "Table moved.");
                }
            }
            EditorAction::AlignTable(id, anchor) => {
                let ([sheet_w, sheet_h], inset) = sheet_dims(&canvas);
                let mut extras = canvas.extras.clone();
                if let Some(tbl) = extras.tables.iter_mut().find(|t| t.id == id) {
                    let tw = tbl.total_width_mm();
                    let th = tbl.total_height_mm();
                    let x = match anchor {
                        TableAnchor::TopLeft => inset + 2.0,
                        TableAnchor::TopRight | TableAnchor::AboveTitleBlock => {
                            (sheet_w - inset - tw - 2.0).max(inset + 2.0)
                        }
                    };
                    let y = match anchor {
                        TableAnchor::TopRight | TableAnchor::TopLeft => sheet_h - inset - 2.0,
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
            EditorAction::RetargetDimensionAnchor {
                id,
                is_end,
                new_rel_mm,
            } => {
                let mut extras = canvas.extras.clone();
                if let Some(dim) = extras.dimensions.iter_mut().find(|d| d.id == id) {
                    if is_end {
                        dim.to_rel_mm = new_rel_mm;
                    } else {
                        dim.from_rel_mm = new_rel_mm;
                    }
                    self.commit_extras(dir, extras, false, "Dimension anchor updated.");
                }
            }
            EditorAction::QuickUpdateDimension {
                id,
                orientation,
                toggle_eq,
            } => {
                let mut extras = canvas.extras.clone();
                if let Some(dim) = extras.dimensions.iter_mut().find(|d| d.id == id) {
                    if let Some(o) = orientation {
                        dim.orientation = o;
                    }
                    if toggle_eq {
                        if dim.override_text.trim() == "EQ" {
                            dim.override_text.clear();
                        } else {
                            dim.override_text = "EQ".into();
                        }
                    }
                    self.drawing_workspace.dim_edit_id = None;
                    self.commit_extras(dir, extras, false, "Dimension updated.");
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
                model_view_id,
            } => {
                let (mut views, sections, details) = current_views();
                let Ok(new_uid) = beamcraft_host::ids::IdSource::system().next_id() else {
                    return;
                };
                let Ok(new_view_id) = DrawingViewId::parse(&new_uid.to_string()) else {
                    return;
                };
                views.push(EditableView {
                    id: Some(new_view_id),
                    plane,
                    scale_denominator: scale,
                    origin,
                    title: (!title.trim().is_empty()).then_some(title),
                    center_at_origin: true,
                });
                let extras_opt = if let Some(mv_id) = model_view_id {
                    let visible = self.visible_elements_for_view(Some(mv_id));
                    if visible.is_empty() {
                        self.drawing_workspace.note = Some(Err(
                            "Selected 3D model view has no visible steel parts (check its filters)."
                                .into(),
                        ));
                        return;
                    }
                    let mut extras = canvas.extras.clone();
                    let mut cfg = extras.default_view_settings.clone();
                    cfg.filter_element_ids = visible;
                    extras.set_view_settings(new_view_id, cfg);
                    Some(extras)
                } else {
                    None
                };
                self.drawing_workspace.selected = Some(SheetSelection::View(new_view_id));
                self.commit_views_and_extras(
                    dir,
                    expected,
                    views,
                    sections,
                    details,
                    extras_opt,
                    "View added to sheet.",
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
                depth_forward_mm,
                depth_behind_mm,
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
                    center_at_origin: true,
                });
                let mut extras = canvas.extras.clone();
                // Inherit parent view's per-view filter elements + apply Tekla 4-point depth slab!
                let parent_cfg = extras.settings_for_view(parent_view_id);
                let mut sec_cfg = extras.default_view_settings.clone();
                sec_cfg.filter_element_ids = parent_cfg.filter_element_ids;
                sec_cfg.section_depth_forward_mm = depth_forward_mm;
                sec_cfg.section_depth_behind_mm = depth_behind_mm;
                extras.set_view_settings(section_id, sec_cfg);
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
                        depth_forward_mm,
                        depth_behind_mm,
                    });
                }
                self.drawing_workspace.selected = Some(SheetSelection::View(section_id));
                self.drawing_workspace.view_edit_id = None;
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
            EditorAction::AddDimensionChain {
                view_id,
                segments,
                orientation,
                offset_mm,
            } => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let mut extras = canvas.extras.clone();
                    let mut last_id = None;
                    for (a_paper_mm, b_paper_mm) in segments {
                        let next_id = next_dim_id(&extras.dimensions);
                        extras.dimensions.push(ViewDimension {
                            id: next_id.clone(),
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
                            vertex_rel_mm: None,
                            offset_mm,
                            decimal_places: self.drawing_workspace.dim_decimals,
                            prefix: self.drawing_workspace.dim_prefix.clone(),
                            suffix: String::new(),
                            units: self.drawing_workspace.dim_units,
                            arrow_style: self.drawing_workspace.dim_arrow,
                            text_height_mm: 2.8,
                            text_placement: DimTextPlacement::Above,
                            show_value: true,
                            override_text: String::new(),
                            fixed: false,
                        });
                        last_id = Some(next_id);
                    }
                    if let Some(id) = last_id {
                        self.drawing_workspace.selected = Some(SheetSelection::Dimension(id));
                    }
                    self.commit_extras(dir, extras, false, "Dimension chain added.");
                }
            }
            EditorAction::AddAngularDimension {
                view_id,
                vertex_paper_mm,
                a_paper_mm,
                b_paper_mm,
                radius_mm,
            } => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let mut extras = canvas.extras.clone();
                    let next_id = next_dim_id(&extras.dimensions);
                    extras.dimensions.push(ViewDimension {
                        id: next_id.clone(),
                        view_id,
                        orientation: DimOrientation::Angular,
                        from_rel_mm: [
                            a_paper_mm[0] - view.origin[0],
                            a_paper_mm[1] - view.origin[1],
                        ],
                        to_rel_mm: [
                            b_paper_mm[0] - view.origin[0],
                            b_paper_mm[1] - view.origin[1],
                        ],
                        vertex_rel_mm: Some([
                            vertex_paper_mm[0] - view.origin[0],
                            vertex_paper_mm[1] - view.origin[1],
                        ]),
                        offset_mm: radius_mm,
                        decimal_places: 1,
                        prefix: String::new(),
                        suffix: "°".into(),
                        units: self.drawing_workspace.dim_units,
                        arrow_style: self.drawing_workspace.dim_arrow,
                        text_height_mm: 2.8,
                        text_placement: DimTextPlacement::Above,
                        show_value: true,
                        override_text: String::new(),
                        fixed: false,
                    });
                    self.drawing_workspace.selected = Some(SheetSelection::Dimension(next_id));
                    self.commit_extras(dir, extras, false, "Angular dimension added.");
                }
            }
            EditorAction::AddRadialDimension {
                view_id,
                center_paper_mm,
                rim_paper_mm,
                is_diameter,
                offset_mm,
            } => {
                if let Some(view) = canvas.views.iter().find(|v| v.id == view_id) {
                    let mut extras = canvas.extras.clone();
                    let next_id = next_dim_id(&extras.dimensions);
                    extras.dimensions.push(ViewDimension {
                        id: next_id.clone(),
                        view_id,
                        orientation: if is_diameter {
                            DimOrientation::Diameter
                        } else {
                            DimOrientation::Radial
                        },
                        from_rel_mm: [
                            center_paper_mm[0] - view.origin[0],
                            center_paper_mm[1] - view.origin[1],
                        ],
                        to_rel_mm: [
                            rim_paper_mm[0] - view.origin[0],
                            rim_paper_mm[1] - view.origin[1],
                        ],
                        vertex_rel_mm: None,
                        offset_mm,
                        decimal_places: self.drawing_workspace.dim_decimals,
                        prefix: String::new(),
                        suffix: String::new(),
                        units: self.drawing_workspace.dim_units,
                        arrow_style: self.drawing_workspace.dim_arrow,
                        text_height_mm: 2.8,
                        text_placement: DimTextPlacement::Above,
                        show_value: true,
                        override_text: String::new(),
                        fixed: false,
                    });
                    self.drawing_workspace.selected = Some(SheetSelection::Dimension(next_id));
                    self.commit_extras(dir, extras, false, "Radial/diameter dimension added.");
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
                        leader: self.drawing_workspace.mark_leader,
                        background_opaque: true,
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
                let ([sheet_w, sheet_h], inset) = sheet_dims(&canvas);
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
                extras.default_view_settings.auto_marks.enabled = show;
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
                // Save landscape, titles and sheet number in extras alongside the sheet furniture.
                let mut extras = canvas.extras.clone();
                extras.landscape = self.drawing_workspace.sheet_landscape;
                extras.title_1 = self.drawing_workspace.title_1.clone();
                extras.title_2 = self.drawing_workspace.title_2.clone();
                extras.title_3 = self.drawing_workspace.title_3.clone();
                extras.sheet_number = self.drawing_workspace.sheet_number.clone();
                let _ = extras.save(&dir);
                self.drawing_workspace.fit_next = true;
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
    TopLeft,
}

enum EditorAction {
    Refresh,
    Publish,
    Export(Format),
    ToggleLandscape(bool),
    CycleColorMode,
    SetColorMode(DrawingColorMode),
    ToggleViewFrames(bool),
    SetStatusFlags(beamcraft_commands::drawing::extras::DrawingStatusFlags),
    ToggleDefaultGrids(bool),
    ToggleDefaultHiddenLines(bool),
    ToggleDefaultFilletLines(bool),
    ToggleLineKind {
        which: u8,
        visible: bool,
    },
    ToggleDefaultGridDims(bool),
    ToggleDefaultOverallDims(bool),
    ApplyDefaultViewSettings(bool),
    AddRevision,
    DeleteRevision(usize),
    ArrangeViews,
    ApplyViewSettings(DrawingViewId),
    ResetViewDefaults(DrawingViewId),
    AddAllMarks(Option<DrawingViewId>),
    ApplyDimensionProps(String),
    ApplyMarkProps(String),
    ApplyTableProps(String),
    DeleteSelected,
    MoveView(DrawingViewId, [f64; 2]),
    MoveTable(String, [f64; 2]),
    AlignTable(String, TableAnchor),
    MoveDimension(String, f64),
    RetargetDimensionAnchor {
        id: String,
        is_end: bool,
        new_rel_mm: [f64; 2],
    },
    QuickUpdateDimension {
        id: String,
        orientation: Option<DimOrientation>,
        toggle_eq: bool,
    },
    MoveMark(String, [f64; 2]),
    AddView {
        plane: String,
        scale: f64,
        origin: [f64; 2],
        title: String,
        model_view_id: Option<beamcraft_model::id::Uuid7>,
    },
    AddSection {
        parent_view_id: DrawingViewId,
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        plane: String,
        cut_mm: f64,
        side: String,
        arrow_side: f64,
        depth_forward_mm: Option<f64>,
        depth_behind_mm: f64,
        origin: [f64; 2],
    },
    AddDetail {
        parent_view_id: DrawingViewId,
        center_paper_mm: [f64; 2],
        radius_mm: f64,
        origin: [f64; 2],
    },
    DeleteView(DrawingViewId),
    AddDimensionChain {
        view_id: DrawingViewId,
        segments: Vec<([f64; 2], [f64; 2])>,
        orientation: DimOrientation,
        offset_mm: f64,
    },
    AddAngularDimension {
        view_id: DrawingViewId,
        vertex_paper_mm: [f64; 2],
        a_paper_mm: [f64; 2],
        b_paper_mm: [f64; 2],
        radius_mm: f64,
    },
    AddRadialDimension {
        view_id: DrawingViewId,
        center_paper_mm: [f64; 2],
        rim_paper_mm: [f64; 2],
        is_diameter: bool,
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

fn sheet_dims(canvas: &DrawingCanvas) -> ([f64; 2], f64) {
    let size = canvas.head.furniture.as_ref().map_or(Sheet::A3, |f| f.size);
    let inset = canvas
        .head
        .furniture
        .as_ref()
        .map_or(DEFAULT_FRAME_INSET_MM, |f| f.frame_inset_mm);
    (canvas.extras.sheet_dimensions_mm(size), inset)
}

fn color_for_mode(mode: DrawingColorMode, color: Color32) -> Color32 {
    match mode {
        DrawingColorMode::Color => color,
        DrawingColorMode::Grayscale => {
            let l = (0.299 * f32::from(color.r())
                + 0.587 * f32::from(color.g())
                + 0.114 * f32::from(color.b()))
            .round() as u8;
            Color32::from_rgba_unmultiplied(l, l, l, color.a())
        }
        DrawingColorMode::BlackAndWhite => Color32::from_rgba_unmultiplied(0, 0, 0, color.a()),
    }
}

fn edit_view_label_fields(ui: &mut Ui, cfg: &mut ViewDisplaySettings) {
    kit::prop_row(ui, "Label pos", |ui| {
        ui.horizontal(|ui| {
            for pos in [
                ViewLabelPosition::Top,
                ViewLabelPosition::Bottom,
                ViewLabelPosition::Hidden,
            ] {
                ui.selectable_value(&mut cfg.label.position, pos, pos.label());
            }
        });
    });
    if cfg.label.position != ViewLabelPosition::Hidden {
        kit::prop_row(ui, "Label align", |ui| {
            ui.horizontal(|ui| {
                for al in [
                    ViewLabelAlign::Left,
                    ViewLabelAlign::Center,
                    ViewLabelAlign::Right,
                ] {
                    ui.selectable_value(&mut cfg.label.align, al, al.label());
                }
            });
        });
        kit::prop_row(ui, "Label scale", |ui| {
            ui.checkbox(&mut cfg.label.show_scale, "Show scale (1:N)");
        });
        kit::prop_row(ui, "Label offset", |ui| {
            ui.add(
                egui::DragValue::new(&mut cfg.label.offset_mm)
                    .range(-25.0..=50.0)
                    .speed(0.5)
                    .suffix(" mm"),
            );
        });
        kit::prop_row(ui, "Label height", |ui| {
            ui.add(
                egui::DragValue::new(&mut cfg.label.text_height_mm)
                    .range(2.0..=8.0)
                    .speed(0.1)
                    .suffix(" mm"),
            );
        });
    }
}

fn edit_view_display_fields(ui: &mut Ui, id_prefix: &str, cfg: &mut ViewDisplaySettings) {
    kit::prop_row(ui, "Grids", |ui| {
        ui.checkbox(&mut cfg.show_grids, "Show grid axes");
    });
    if cfg.show_grids {
        kit::prop_row(ui, "Bubbles", |ui| {
            egui::ComboBox::from_id_salt((id_prefix, "grid-bub"))
                .width(ui.available_width())
                .selected_text(cfg.grid_bubbles.label())
                .show_ui(ui, |ui| {
                    for b in [
                        GridBubbleMode::Both,
                        GridBubbleMode::Start,
                        GridBubbleMode::End,
                        GridBubbleMode::None,
                    ] {
                        ui.selectable_value(&mut cfg.grid_bubbles, b, b.label());
                    }
                });
        });
        kit::prop_row(ui, "Grid ext", |ui| {
            ui.add(
                egui::DragValue::new(&mut cfg.grid_extension_mm)
                    .range(2.0..=30.0)
                    .speed(0.5)
                    .suffix(" mm"),
            );
        });
    }
    kit::prop_row(ui, "Parts", |ui| {
        egui::ComboBox::from_id_salt((id_prefix, "part-rep"))
            .width(ui.available_width())
            .selected_text(cfg.representation.label())
            .show_ui(ui, |ui| {
                for r in [
                    PartRepresentation::Exact,
                    PartRepresentation::Outline,
                    PartRepresentation::Symbol,
                ] {
                    ui.selectable_value(&mut cfg.representation, r, r.label());
                }
            });
    });
    ui.add_space(4.0);
    ui.label(RichText::new("Part lines (4 types)").size(11.0).strong());
    edit_line_row(
        ui,
        (id_prefix, "ln-vis"),
        "Visible",
        &mut cfg.lines.visible_lines,
    );
    edit_line_row(
        ui,
        (id_prefix, "ln-hid"),
        "Hidden",
        &mut cfg.lines.hidden_lines,
    );
    edit_line_row(
        ui,
        (id_prefix, "ln-own"),
        "Own hidden",
        &mut cfg.lines.own_hidden_lines,
    );
    edit_line_row(
        ui,
        (id_prefix, "ln-ref"),
        "Reference",
        &mut cfg.lines.reference_lines,
    );
    cfg.show_center_lines = cfg.lines.reference_lines.visible;
    cfg.show_hidden_lines = cfg.lines.hidden_lines.visible || cfg.lines.own_hidden_lines.visible;
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut cfg.lines.show_fillet_lines, "Fillet / radius lines");
        ui.checkbox(&mut cfg.show_bolts, "Bolts");
        ui.checkbox(&mut cfg.show_welds, "Welds");
    });
}

fn edit_line_row(ui: &mut Ui, id: (&str, &str), label: &str, line: &mut LineAppearance) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut line.visible, label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            egui::ComboBox::from_id_salt((id, "col"))
                .width(64.0)
                .selected_text(line.color.label())
                .show_ui(ui, |ui| {
                    for c in LineColor::ALL {
                        ui.selectable_value(&mut line.color, c, c.label());
                    }
                });
            egui::ComboBox::from_id_salt((id, "sty"))
                .width(68.0)
                .selected_text(line.style.label())
                .show_ui(ui, |ui| {
                    for st in LineStyle::ALL {
                        ui.selectable_value(&mut line.style, st, st.label());
                    }
                });
        });
    });
}

fn edit_auto_dim_fields(ui: &mut Ui, id_prefix: &str, cfg: &mut ViewDisplaySettings) {
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut cfg.auto_dims.grid_dimensions, "Grid dims");
        ui.checkbox(&mut cfg.auto_dims.overall_dimensions, "Overall dims");
    });
    kit::prop_row(ui, "Offset", |ui| {
        ui.add(
            egui::DragValue::new(&mut cfg.auto_dims.offset_mm)
                .range(4.0..=30.0)
                .speed(0.5)
                .suffix(" mm"),
        );
    });
    kit::prop_row(ui, "Arrows", |ui| {
        egui::ComboBox::from_id_salt((id_prefix, "adim-arr"))
            .width(ui.available_width())
            .selected_text(cfg.auto_dims.arrow_style.label())
            .show_ui(ui, |ui| {
                for st in [
                    DimArrowStyle::Tick,
                    DimArrowStyle::FilledArrow,
                    DimArrowStyle::Dot,
                ] {
                    ui.selectable_value(&mut cfg.auto_dims.arrow_style, st, st.label());
                }
            });
    });
}

fn edit_auto_mark_fields(ui: &mut Ui, id_prefix: &str, cfg: &mut ViewDisplaySettings) {
    kit::prop_row(ui, "Auto marks", |ui| {
        ui.checkbox(&mut cfg.auto_marks.enabled, "Show on parts");
    });
    if cfg.auto_marks.enabled {
        kit::prop_row(ui, "Elements", |ui| {
            ui.horizontal_wrapped(|ui| {
                for elem in MarkElement::ALL {
                    let mut present = cfg.auto_marks.elements.contains(&elem);
                    if ui.checkbox(&mut present, elem.label()).changed() {
                        if present {
                            cfg.auto_marks.elements.push(elem);
                        } else {
                            cfg.auto_marks.elements.retain(|e| *e != elem);
                        }
                    }
                }
            });
        });
        kit::prop_row(ui, "Frame", |ui| {
            egui::ComboBox::from_id_salt((id_prefix, "amrk-frm"))
                .width(ui.available_width())
                .selected_text(cfg.auto_marks.frame.label())
                .show_ui(ui, |ui| {
                    for f in [
                        MarkFrame::None,
                        MarkFrame::Box,
                        MarkFrame::Circle,
                        MarkFrame::Underline,
                    ] {
                        ui.selectable_value(&mut cfg.auto_marks.frame, f, f.label());
                    }
                });
        });
        kit::prop_row(ui, "Text, mm", |ui| {
            ui.add(
                egui::DragValue::new(&mut cfg.auto_marks.text_height_mm)
                    .range(1.8..=8.0)
                    .speed(0.2)
                    .suffix(" mm"),
            );
        });
    }
}

fn paint_styled_line(painter: &egui::Painter, a: Pos2, b: Pos2, style: LineStyle, stroke: Stroke) {
    match style {
        LineStyle::Solid => {
            painter.line_segment([a, b], stroke);
        }
        LineStyle::Dashed => paint_dashed_line(painter, a, b, stroke),
        LineStyle::DashDot => paint_dash_dot_line(painter, a, b, stroke),
        LineStyle::Dotted => {
            let d = b - a;
            let len = d.length();
            if len < 1.0 {
                return;
            }
            let dir = d / len;
            let mut t = 0.0_f32;
            while t < len {
                let next = (t + 1.5).min(len);
                painter.line_segment([a + dir * t, a + dir * next], stroke);
                t += 4.0;
            }
        }
    }
}

fn paint_dashed_line(painter: &egui::Painter, a: Pos2, b: Pos2, stroke: Stroke) {
    let d = b - a;
    let len = d.length();
    if len < 1.0 {
        return;
    }
    let dir = d / len;
    let dash = 5.0_f32;
    let gap = 3.5_f32;
    let mut t = 0.0_f32;
    while t < len {
        let next = (t + dash).min(len);
        painter.line_segment([a + dir * t, a + dir * next], stroke);
        t += dash + gap;
    }
}

fn paint_dash_dot_line(painter: &egui::Painter, a: Pos2, b: Pos2, stroke: Stroke) {
    let d = b - a;
    let len = d.length();
    if len < 1.0 {
        return;
    }
    let dir = d / len;
    let pattern = [14.0_f32, 4.0, 2.5, 4.0];
    let mut t = 0.0_f32;
    let mut idx = 0usize;
    while t < len {
        let seg = pattern.get(idx % pattern.len()).copied().unwrap_or(4.0);
        let next = (t + seg).min(len);
        if idx.is_multiple_of(2) {
            painter.line_segment([a + dir * t, a + dir * next], stroke);
        }
        t = next;
        idx += 1;
    }
}

fn paint_dim_terminators_2d(
    painter: &egui::Painter,
    la: [f64; 2],
    lb: [f64; 2],
    style: DimArrowStyle,
    to_screen: &dyn Fn([f64; 2]) -> Pos2,
    zoom: f32,
    color: Color32,
) {
    let dx = lb[0] - la[0];
    let dy = lb[1] - la[1];
    let len = dx.hypot(dy);
    if !len.is_finite() || len < 0.1 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let nx = -uy;
    let ny = ux;
    let st = Stroke::new((0.35 * zoom).clamp(1.1, 2.0), color);
    match style {
        DimArrowStyle::Tick => {
            let t = 1.6_f64.min(len * 0.35);
            let tx = (ux + nx) * (t * 0.707);
            let ty = (uy + ny) * (t * 0.707);
            for pt in [la, lb] {
                painter.line_segment(
                    [
                        to_screen([pt[0] - tx, pt[1] - ty]),
                        to_screen([pt[0] + tx, pt[1] + ty]),
                    ],
                    st,
                );
            }
        }
        DimArrowStyle::FilledArrow => {
            let head = 2.6_f64.min(len * 0.4);
            let wing = head * 0.34;
            for (pt, sign) in [(la, 1.0), (lb, -1.0)] {
                let p0 = to_screen(pt);
                let p1 = to_screen([
                    pt[0] + sign * ux * head + nx * wing,
                    pt[1] + sign * uy * head + ny * wing,
                ]);
                let p2 = to_screen([
                    pt[0] + sign * ux * head - nx * wing,
                    pt[1] + sign * uy * head - ny * wing,
                ]);
                painter.add(egui::Shape::convex_polygon(
                    vec![p0, p1, p2],
                    color,
                    Stroke::NONE,
                ));
            }
        }
        DimArrowStyle::Dot => {
            let r = (0.9 * zoom).clamp(2.0, 4.0);
            painter.circle_filled(to_screen(la), r, color);
            painter.circle_filled(to_screen(lb), r, color);
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapKind {
    Grid,
    Center,
    End,
    Mid,
    Edge,
}

impl SnapKind {
    const fn priority(self) -> u8 {
        match self {
            Self::Grid => 0,
            Self::Center => 1,
            Self::End => 2,
            Self::Mid => 3,
            Self::Edge => 4,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Grid => "Grid",
            Self::Center => "Center",
            Self::End => "End",
            Self::Mid => "Mid",
            Self::Edge => "Edge",
        }
    }

    const fn color(self) -> Color32 {
        match self {
            Self::Grid => Color32::from_rgb(14, 116, 144),
            Self::Center => Color32::from_rgb(0, 180, 216),
            Self::End => Color32::from_rgb(22, 163, 74),
            Self::Mid => Color32::from_rgb(217, 119, 6),
            Self::Edge => Color32::from_rgb(2, 132, 199),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SnapPoint {
    view_id: DrawingViewId,
    pos: [f64; 2],
    kind: SnapKind,
}

#[derive(Debug, Clone, Copy)]
struct SnapEdge {
    view_id: DrawingViewId,
    a: [f64; 2],
    b: [f64; 2],
    is_grid: bool,
}

#[derive(Debug, Clone, Copy)]
struct SnapCircle {
    view_id: DrawingViewId,
    center: [f64; 2],
    radius: f64,
}

#[derive(Debug, Clone, Copy)]
struct SnapHit {
    view_id: DrawingViewId,
    pos: [f64; 2],
    kind: SnapKind,
    edge: Option<SnapEdge>,
}

fn push_edge_snaps(
    view_id: DrawingViewId,
    a: [f64; 2],
    b: [f64; 2],
    points: &mut Vec<SnapPoint>,
    edges: &mut Vec<SnapEdge>,
) {
    points.push(SnapPoint {
        view_id,
        pos: a,
        kind: SnapKind::End,
    });
    points.push(SnapPoint {
        view_id,
        pos: b,
        kind: SnapKind::End,
    });
    let len = (b[0] - a[0]).hypot(b[1] - a[1]);
    if len >= 0.4 {
        points.push(SnapPoint {
            view_id,
            pos: [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])],
            kind: SnapKind::Mid,
        });
        edges.push(SnapEdge {
            view_id,
            a,
            b,
            is_grid: false,
        });
    }
}

/// Detects circular bolt-hole loops (closed polygons of 8..=48 short segments with uniform radius)
/// and registers their exact centres for `Center` snap and 1-click `Ø / R` dimensioning.
fn detect_circle_snaps(
    view_id: DrawingViewId,
    edges: &[([f64; 2], [f64; 2])],
    points: &mut Vec<SnapPoint>,
    circles: &mut Vec<SnapCircle>,
) {
    // Only short edges can belong to circular bolt-hole approximations.
    let short: Vec<([f64; 2], [f64; 2])> = edges
        .iter()
        .copied()
        .filter(|(a, b)| {
            let l = (b[0] - a[0]).hypot(b[1] - a[1]);
            (0.05..=3.0).contains(&l)
        })
        .take(512)
        .collect();
    let n = short.len();
    if n < 8 {
        return;
    }
    let mut visited = vec![false; n];
    let tol = 0.08;
    for start in 0..n {
        if visited.get(start).copied().unwrap_or(true) {
            continue;
        }
        let mut stack = vec![start];
        let mut comp_pts: Vec<[f64; 2]> = Vec::new();
        let mut comp_edges = 0usize;
        if let Some(slot) = visited.get_mut(start) {
            *slot = true;
        }
        while let Some(idx) = stack.pop() {
            let Some(&(a, b)) = short.get(idx) else {
                continue;
            };
            comp_edges += 1;
            comp_pts.push(a);
            comp_pts.push(b);
            for j in 0..n {
                if visited.get(j).copied().unwrap_or(true) {
                    continue;
                }
                let Some(&(ca, cb)) = short.get(j) else {
                    continue;
                };
                let touches = (a[0] - ca[0]).hypot(a[1] - ca[1]) <= tol
                    || (a[0] - cb[0]).hypot(a[1] - cb[1]) <= tol
                    || (b[0] - ca[0]).hypot(b[1] - ca[1]) <= tol
                    || (b[0] - cb[0]).hypot(b[1] - cb[1]) <= tol;
                if touches {
                    if let Some(slot) = visited.get_mut(j) {
                        *slot = true;
                    }
                    stack.push(j);
                }
            }
        }
        if !(8..=48).contains(&comp_edges) {
            continue;
        }
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for p in &comp_pts {
            lo[0] = lo[0].min(p[0]);
            lo[1] = lo[1].min(p[1]);
            hi[0] = hi[0].max(p[0]);
            hi[1] = hi[1].max(p[1]);
        }
        let rx = 0.5 * (hi[0] - lo[0]);
        let ry = 0.5 * (hi[1] - lo[1]);
        let r = 0.5 * (rx + ry);
        if r < 0.2 || r > 15.0 || (rx - ry).abs() > r * 0.12 {
            continue;
        }
        let center = [0.5 * (lo[0] + hi[0]), 0.5 * (lo[1] + hi[1])];
        let all_on_ring = comp_pts.iter().all(|p| {
            let d = (p[0] - center[0]).hypot(p[1] - center[1]);
            (d - r).abs() <= r * 0.12 + 0.05
        });
        if all_on_ring {
            points.push(SnapPoint {
                view_id,
                pos: center,
                kind: SnapKind::Center,
            });
            circles.push(SnapCircle {
                view_id,
                center,
                radius: r,
            });
        }
    }
}

fn project_onto_segment(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> ([f64; 2], f64) {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 <= 1e-9 {
        return (a, (p[0] - a[0]).hypot(p[1] - a[1]));
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    let proj = [a[0] + dx * t, a[1] + dy * t];
    (proj, (p[0] - proj[0]).hypot(p[1] - proj[1]))
}

fn find_best_snap(
    point: [f64; 2],
    points: &[SnapPoint],
    edges: &[SnapEdge],
    max_dist_mm: f64,
) -> Option<SnapHit> {
    let mut best_pt: Option<(SnapPoint, f64)> = None;
    for &cand in points {
        let d = (cand.pos[0] - point[0]).hypot(cand.pos[1] - point[1]);
        if d > max_dist_mm {
            continue;
        }
        let better = match best_pt {
            None => true,
            Some((prev, pd)) => {
                // Higher priority wins if within close range; otherwise nearest wins.
                if cand.kind.priority() < prev.kind.priority() && d <= pd + max_dist_mm * 0.25 {
                    true
                } else if cand.kind.priority() > prev.kind.priority()
                    && pd <= d + max_dist_mm * 0.25
                {
                    false
                } else {
                    d < pd
                }
            }
        };
        if better {
            best_pt = Some((cand, d));
        }
    }

    // Also find nearest edge (to highlight parent reference line or snap onto an edge/grid).
    let mut best_edge: Option<(SnapEdge, [f64; 2], f64)> = None;
    for &edge in edges {
        let (proj, d) = project_onto_segment(point, edge.a, edge.b);
        if d <= max_dist_mm && best_edge.is_none_or(|(_, _, bd)| d < bd) {
            best_edge = Some((edge, proj, d));
        }
    }

    if let Some((pt, _)) = best_pt {
        let edge = best_edge
            .filter(|(e, _, _)| e.view_id == pt.view_id)
            .map(|(e, _, _)| e);
        return Some(SnapHit {
            view_id: pt.view_id,
            pos: pt.pos,
            kind: pt.kind,
            edge,
        });
    }
    best_edge.map(|(edge, pos, _)| SnapHit {
        view_id: edge.view_id,
        pos,
        kind: if edge.is_grid {
            SnapKind::Grid
        } else {
            SnapKind::Edge
        },
        edge: Some(edge),
    })
}

fn paint_snap_marker(painter: &egui::Painter, s: Pos2, kind: SnapKind) {
    let col = kind.color();
    let st = Stroke::new(1.7, col);
    match kind {
        SnapKind::End => {
            painter.rect_stroke(
                Rect::from_center_size(s, vec2(9.0, 9.0)),
                0.0,
                st,
                StrokeKind::Inside,
            );
        }
        SnapKind::Mid => {
            painter.add(egui::Shape::closed_line(
                vec![s + vec2(0.0, -5.5), s + vec2(5.5, 4.5), s + vec2(-5.5, 4.5)],
                st,
            ));
        }
        SnapKind::Center => {
            painter.circle_stroke(s, 5.5, st);
            painter.line_segment([s + vec2(-7.5, 0.0), s + vec2(7.5, 0.0)], st);
            painter.line_segment([s + vec2(0.0, -7.5), s + vec2(0.0, 7.5)], st);
        }
        SnapKind::Grid => {
            painter.add(egui::Shape::closed_line(
                vec![
                    s + vec2(0.0, -6.0),
                    s + vec2(6.0, 0.0),
                    s + vec2(0.0, 6.0),
                    s + vec2(-6.0, 0.0),
                ],
                st,
            ));
        }
        SnapKind::Edge => {
            painter.line_segment([s + vec2(-4.5, -4.5), s + vec2(4.5, 4.5)], st);
            painter.line_segment([s + vec2(-4.5, 4.5), s + vec2(4.5, -4.5)], st);
        }
    }
    paint_hud_pill(painter, s + vec2(22.0, -14.0), kind.label(), col);
}

fn paint_hud_pill(painter: &egui::Painter, center: Pos2, text: &str, border: Color32) {
    let galley =
        painter.layout_no_wrap(text.to_owned(), FontId::proportional(10.5), Color32::WHITE);
    let pad = vec2(5.0, 2.0);
    let rect = Rect::from_center_size(center, galley.size() + pad * 2.0);
    painter.rect_filled(rect, 3.0, Color32::from_rgba_unmultiplied(15, 23, 42, 225));
    painter.rect_stroke(rect, 3.0, Stroke::new(1.0, border), StrokeKind::Inside);
    painter.galley(rect.min + pad, galley, Color32::WHITE);
}

fn resolve_chain_orientation(
    tool: DrawTool,
    forced: Option<DimOrientation>,
    points: &[[f64; 2]],
    cursor: [f64; 2],
) -> DimOrientation {
    if let Some(o) = forced {
        return o;
    }
    match tool {
        DrawTool::DimHorizontal => return DimOrientation::Horizontal,
        DrawTool::DimVertical => return DimOrientation::Vertical,
        _ => {}
    }
    if points.len() < 2 {
        return DimOrientation::Horizontal;
    }
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for p in points {
        lo[0] = lo[0].min(p[0]);
        lo[1] = lo[1].min(p[1]);
        hi[0] = hi[0].max(p[0]);
        hi[1] = hi[1].max(p[1]);
    }
    let dx = hi[0] - lo[0];
    let dy = hi[1] - lo[1];
    if dy < 0.35 && dx >= 0.35 {
        return DimOrientation::Horizontal;
    }
    if dx < 0.35 && dy >= 0.35 {
        return DimOrientation::Vertical;
    }
    // Smart Revit/BIMCraft auto-orientation based on where cursor pulls the dimension line:
    // pulling above/below the points measures Horizontal; pulling left/right measures Vertical.
    let outside_y = (cursor[1] - hi[1]).max(lo[1] - cursor[1]).max(0.0);
    let outside_x = (cursor[0] - hi[0]).max(lo[0] - cursor[0]).max(0.0);
    if outside_y > outside_x + 1.0 {
        DimOrientation::Horizontal
    } else if outside_x > outside_y + 1.0 {
        DimOrientation::Vertical
    } else if points.len() == 2 && dx > 0.5 && dy > 0.5 {
        DimOrientation::Aligned
    } else if dx >= dy {
        DimOrientation::Horizontal
    } else {
        DimOrientation::Vertical
    }
}

type PaperSegment = ([f64; 2], [f64; 2]);

/// Builds sorted consecutive chain segments and a unified offset so every segment in the chain
/// sits on the exact same collinear dimension line!
fn build_chain_segments(
    points: &[[f64; 2]],
    cursor: [f64; 2],
    orientation: DimOrientation,
    locked_offset: Option<f64>,
) -> (Vec<PaperSegment>, f64) {
    if points.len() < 2 {
        return (Vec::new(), 8.0);
    }
    let mut ordered = points.to_vec();
    match orientation {
        DimOrientation::Horizontal => {
            ordered.sort_by(|a, b| a[0].total_cmp(&b[0]));
            let mut hi_y = f64::NEG_INFINITY;
            let mut lo_y = f64::INFINITY;
            for p in &ordered {
                hi_y = hi_y.max(p[1]);
                lo_y = lo_y.min(p[1]);
            }
            let target_y = if let Some(off) = locked_offset {
                if off >= 0.0 { hi_y + off } else { lo_y + off }
            } else if cursor[1] >= 0.5 * (hi_y + lo_y) {
                cursor[1].max(hi_y + 4.0)
            } else {
                cursor[1].min(lo_y - 4.0)
            };
            // To keep all witness tips collinear on `target_y`, project anchors onto their X
            // and compute the uniform offset against their common baseline.
            let mut segs = Vec::new();
            let mut common_y = if target_y >= 0.5 * (hi_y + lo_y) {
                hi_y
            } else {
                lo_y
            };
            let off = ((target_y - common_y) * 10.0).round() / 10.0;
            // If points sit at different Y elevations, keep each point's true Y when 2 points;
            // for 3+ points keep true Y if all share max/min, else clamp offset per segment.
            let _ = &mut common_y;
            for pair in ordered.windows(2) {
                if let [a, b] = pair
                    && (b[0] - a[0]).abs() >= 0.1
                {
                    segs.push((*a, *b));
                }
            }
            // For 2+ segments with varying Y anchors, store exact aligned Y by setting all
            // segment offsets using the overall hi_y/lo_y when they match; if they differ,
            // align the anchors' projection reference cleanly to `common_y` only if needed.
            if segs.len() >= 2
                && let Some(first_pt) = ordered.first()
            {
                let uniform_y = ordered.iter().all(|p| (p[1] - first_pt[1]).abs() < 0.2);
                if !uniform_y {
                    // Use the average Y anchor reference so all segments share one straight dim line.
                    let base = if off >= 0.0 { hi_y } else { lo_y };
                    let aligned_segs: Vec<([f64; 2], [f64; 2])> = segs
                        .into_iter()
                        .map(|(a, b)| ([a[0], base], [b[0], base]))
                        .collect();
                    return (aligned_segs, off);
                }
            }
            (segs, off)
        }
        DimOrientation::Vertical => {
            ordered.sort_by(|a, b| a[1].total_cmp(&b[1]));
            let mut hi_x = f64::NEG_INFINITY;
            let mut lo_x = f64::INFINITY;
            for p in &ordered {
                hi_x = hi_x.max(p[0]);
                lo_x = lo_x.min(p[0]);
            }
            let target_x = if let Some(off) = locked_offset {
                if off >= 0.0 { hi_x + off } else { lo_x + off }
            } else if cursor[0] >= 0.5 * (hi_x + lo_x) {
                cursor[0].max(hi_x + 4.0)
            } else {
                cursor[0].min(lo_x - 4.0)
            };
            let base = if target_x >= 0.5 * (hi_x + lo_x) {
                hi_x
            } else {
                lo_x
            };
            let off = ((target_x - base) * 10.0).round() / 10.0;
            let mut segs = Vec::new();
            for pair in ordered.windows(2) {
                if let [a, b] = pair
                    && (b[1] - a[1]).abs() >= 0.1
                {
                    segs.push((*a, *b));
                }
            }
            if segs.len() >= 2
                && let Some(first_pt) = ordered.first()
            {
                let uniform_x = ordered.iter().all(|p| (p[0] - first_pt[0]).abs() < 0.2);
                if !uniform_x {
                    let aligned_segs: Vec<([f64; 2], [f64; 2])> = segs
                        .into_iter()
                        .map(|(a, b)| ([base, a[1]], [base, b[1]]))
                        .collect();
                    return (aligned_segs, off);
                }
            }
            (segs, off)
        }
        _ => {
            let Some(&first) = ordered.first() else {
                return (Vec::new(), 8.0);
            };
            let Some(&last) = ordered.last() else {
                return (Vec::new(), 8.0);
            };
            let off = locked_offset.unwrap_or_else(|| {
                (compute_dim_offset(first, last, cursor, DimOrientation::Aligned) * 10.0).round()
                    / 10.0
            });
            let mut segs = Vec::new();
            for pair in ordered.windows(2) {
                if let [a, b] = pair
                    && (b[0] - a[0]).hypot(b[1] - a[1]) >= 0.1
                {
                    segs.push((*a, *b));
                }
            }
            (segs, off)
        }
    }
}

fn next_dim_id(existing: &[ViewDimension]) -> String {
    let mut n = existing.len() + 1;
    loop {
        let cand = format!("dim-{n}");
        if !existing.iter().any(|d| d.id == cand) {
            return cand;
        }
        n += 1;
    }
}

fn hit_test_dimension_anchor(
    canvas: &DrawingCanvas,
    selected: Option<&SheetSelection>,
    point: [f64; 2],
    tol_mm: f64,
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<(String, DrawingViewId, bool)> {
    let Some(SheetSelection::Dimension(sel_id)) = selected else {
        return None;
    };
    let dim = canvas.extras.dimensions.iter().find(|d| d.id == *sel_id)?;
    let view = canvas.views.iter().find(|v| v.id == dim.view_id)?;
    let orig = view_origin(view);
    let a = [orig[0] + dim.from_rel_mm[0], orig[1] + dim.from_rel_mm[1]];
    let b = [orig[0] + dim.to_rel_mm[0], orig[1] + dim.to_rel_mm[1]];
    if (point[0] - a[0]).hypot(point[1] - a[1]) <= tol_mm {
        return Some((dim.id.clone(), dim.view_id, false));
    }
    if (point[0] - b[0]).hypot(point[1] - b[1]) <= tol_mm {
        return Some((dim.id.clone(), dim.view_id, true));
    }
    None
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
        _ => {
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

fn snap_hv(a: [f64; 2], b: [f64; 2]) -> [f64; 2] {
    if (b[0] - a[0]).abs() >= (b[1] - a[1]).abs() {
        [b[0], a[1]]
    } else {
        [a[0], b[1]]
    }
}

/// Returns `(arrow_side_sign, signed_perp_distance_mm)` from cut line `a -> b` to `cursor`.
fn section_signed_depth(a: [f64; 2], b: [f64; 2], cursor: [f64; 2]) -> (f64, f64) {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = dx.hypot(dy);
    if len < 1e-6 {
        return (1.0, 0.0);
    }
    let nx = -dy / len;
    let ny = dx / len;
    let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
    let dist = (cursor[0] - mid[0]) * nx + (cursor[1] - mid[1]) * ny;
    (if dist >= 0.0 { 1.0 } else { -1.0 }, dist)
}

/// Paints Tekla-style section direction arrows and shaded viewing-depth box around cut line `a -> b`.
#[allow(clippy::too_many_arguments)]
fn paint_section_depth_box(
    painter: &egui::Painter,
    a: [f64; 2],
    b: [f64; 2],
    arrow_side: f64,
    fwd_paper: f64,
    bwd_paper: f64,
    label: &str,
    to_screen: &dyn Fn([f64; 2]) -> Pos2,
    sec_col: Color32,
) {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = dx.hypot(dy);
    if len <= 0.5 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let sign = if arrow_side >= 0.0 { 1.0 } else { -1.0 };
    let nx = -uy * sign;
    let ny = ux * sign;
    if fwd_paper > 0.2 {
        let p0 = a;
        let p1 = b;
        let p2 = [b[0] + nx * fwd_paper, b[1] + ny * fwd_paper];
        let p3 = [a[0] + nx * fwd_paper, a[1] + ny * fwd_paper];
        painter.add(egui::Shape::convex_polygon(
            vec![to_screen(p0), to_screen(p1), to_screen(p2), to_screen(p3)],
            Color32::from_rgba_unmultiplied(0, 180, 216, 36),
            Stroke::new(1.1, theme::BRAND),
        ));
    }
    if bwd_paper > 0.2 {
        let p0 = [a[0] - nx * bwd_paper, a[1] - ny * bwd_paper];
        let p1 = [b[0] - nx * bwd_paper, b[1] - ny * bwd_paper];
        let p2 = b;
        let p3 = a;
        painter.add(egui::Shape::convex_polygon(
            vec![to_screen(p0), to_screen(p1), to_screen(p2), to_screen(p3)],
            Color32::from_rgba_unmultiplied(99, 102, 241, 28),
            Stroke::new(1.0, Color32::from_rgb(99, 102, 241)),
        ));
    }
    let sec_stroke = Stroke::new(1.8, sec_col);
    for pt in [a, b] {
        let tip = [pt[0] + nx * 6.5, pt[1] + ny * 6.5];
        painter.line_segment([to_screen(pt), to_screen(tip)], sec_stroke);
        let head_l = [tip[0] - nx * 2.2 - ux * 1.1, tip[1] - ny * 2.2 - uy * 1.1];
        let head_r = [tip[0] - nx * 2.2 + ux * 1.1, tip[1] - ny * 2.2 + uy * 1.1];
        painter.add(egui::Shape::convex_polygon(
            vec![to_screen(tip), to_screen(head_l), to_screen(head_r)],
            sec_col,
            Stroke::NONE,
        ));
        painter.text(
            to_screen([tip[0] + nx * 2.6, tip[1] + ny * 2.6]),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::proportional(12.0),
            sec_col,
        );
    }
}

fn find_view_at(
    canvas: &DrawingCanvas,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<DrawingViewId> {
    hit_test_view(canvas, None, point, view_origin).map(|v| v.id)
}

fn view_frame_pad(canvas: &DrawingCanvas, view: &CanvasView) -> f64 {
    let cfg = canvas.extras.settings_for_view(view.id);
    if cfg.show_grids {
        cfg.grid_extension_mm + 4.5
    } else {
        3.5
    }
}

fn hit_test_view_single(
    canvas: &DrawingCanvas,
    view: &CanvasView,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> bool {
    let orig = view_origin(view);
    let dx = orig[0] - view.origin[0];
    let dy = orig[1] - view.origin[1];
    if let Some([lx, ly, hx, hy]) = view.bounds_mm {
        let pad = view_frame_pad(canvas, view) + 4.0;
        let cx = 0.5 * (lx + hx) + dx;
        let cy = 0.5 * (ly + hy) + dy;
        let half_w = (0.5 * (hx - lx) + pad).max(8.0);
        let half_h = (0.5 * (hy - ly) + pad).max(8.0);
        point[0] >= cx - half_w
            && point[0] <= cx + half_w
            && point[1] >= cy - half_h
            && point[1] <= cy + half_h
    } else {
        (point[0] - orig[0]).hypot(point[1] - orig[1]) <= 14.0
    }
}

fn hit_test_view<'a>(
    canvas: &'a DrawingCanvas,
    selected: Option<&SheetSelection>,
    point: [f64; 2],
    view_origin: &dyn Fn(&CanvasView) -> [f64; 2],
) -> Option<&'a CanvasView> {
    // Check the currently selected view first so dragging a selected section or detail
    // never gets hijacked by a nearby parent view.
    if let Some(SheetSelection::View(sel_id)) = selected
        && let Some(view) = canvas.views.iter().find(|v| v.id == *sel_id)
        && hit_test_view_single(canvas, view, point, view_origin)
    {
        return Some(view);
    }
    // Iterate in reverse so sections/details (drawn later) take priority over primary view.
    canvas
        .views
        .iter()
        .rev()
        .find(|view| hit_test_view_single(canvas, view, point, view_origin))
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
        match dim.orientation {
            DimOrientation::Angular => {
                if let Some(v_rel) = dim.vertex_rel_mm {
                    let v = [orig[0] + v_rel[0], orig[1] + v_rel[1]];
                    if let Some(geom) = angular_dim_geometry(v, a, b, dim.offset_mm)
                        && ((point[0] - geom.label_pos[0]).hypot(point[1] - geom.label_pos[1])
                            <= 8.0
                            || geom.arc_points.windows(2).any(|w| {
                                matches!(w, [p0, p1] if point_to_segment_dist(point, *p0, *p1) <= 4.5)
                            }))
                    {
                        return Some(dim);
                    }
                }
            }
            DimOrientation::Radial | DimOrientation::Diameter => {
                let is_diam = dim.orientation == DimOrientation::Diameter;
                if let Some(geom) =
                    radial_dim_geometry(a, b, dim.offset_mm, is_diam, view.scale_denominator)
                    && (point_to_segment_dist(point, geom.line_start, geom.line_end) <= 4.5
                        || point_to_segment_dist(point, geom.line_end, geom.shelf_end) <= 5.5)
                {
                    return Some(dim);
                }
            }
            _ => {
                if let Some((la, lb, _)) =
                    dimension_geometry(a, b, dim.orientation, dim.offset_mm, view.scale_denominator)
                {
                    let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
                    if point_to_segment_dist(point, la, lb) <= 5.5
                        || point_to_segment_dist(point, a, la) <= 3.5
                        || point_to_segment_dist(point, b, lb) <= 3.5
                        || (point[0] - mid[0]).hypot(point[1] - (mid[1] + 2.0)) <= 8.0
                    {
                        return Some(dim);
                    }
                }
            }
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
