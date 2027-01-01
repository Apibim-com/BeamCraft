// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

use super::{Failure, Reply, Request, exchange, malformed, unknown_outcome};
use crate::assembly::assemblies;
use crate::bom;
use crate::drawing::document::{DocumentRevision, DocumentStore, State};
use crate::drawing::extras::{
    AutoDimSettings, AutoMarkSettings, DimArrowStyle, DimOrientation, DimTextPlacement, DimUnits,
    DrawingExtras, DrawingKind, DrawingTable, DrawingTableScope, DrawingTableSource,
    GridBubbleMode, LineAppearance, LineColor, LineStyle, MarkElement, MarkFrame,
    PartLinesSettings, PartRepresentation, ViewDimension, ViewDisplaySettings, ViewLabelAlign,
    ViewLabelPosition, push_circle_strokes,
};
use crate::drawing::operations::{
    DocumentContext, DocumentEdit, Format, ViewOrigin, capture_drawing, edit_drawing,
    inspect_drawing, published_drawings, resolve_published, view_id,
};
use crate::plate::inspect as inspect_model;
use crate::project::creation::fresh_id;
use crate::schedules;
use crate::worker::tables::{TablePreset, evaluate_table};
use beamcraft_engine::drawing::projection::{self, DimensionProjection, EdgeCategory};
use beamcraft_engine::drawing::sheet::{
    SheetOverlayLayer, SheetOverlayText, TITLE_BLOCK_HEIGHT_MM, export_interactive_sheet,
    sanitize_overlay_text,
};
use beamcraft_engine::drawing::{
    CutSide, DetailSpec, DimensionSpec, DraftingGeometry, DraftingSpec, Drawing, DrawingFont,
    DrawingSpec, LayerSpec, LineType, MAX_SUBJECTS, Plane, SectionSpec, ViewSpec,
};
use beamcraft_engine::numbering::{GroupKind, PartKind};
use beamcraft_engine::query::feature::{
    FeatureGeometry, FeatureId, FeatureKind, list_features, lookup_feature,
};
use beamcraft_host::{control::Control, revision::ExpectedBase};
use beamcraft_model::ErrorCode;
use beamcraft_model::drawing::Freshness;
use beamcraft_model::id::{
    ActorId, DimensionId, DocumentVersionId, DraftingEntityId, DrawingId, DrawingViewId, ElementId,
    OpId, RevisionId,
};
use beamcraft_model::sheet::{DEFAULT_FRAME_INSET_MM, Sheet, SheetFrame, SheetSpec, TitleBlock};
use serde::{Deserialize, Serialize};
use session::{Refusal, pipeline::integrity};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

macro_rules! uuid_wire {
    ($module:ident, $id:ident) => {
        mod $module {
            use super::$id;
            use serde::{Deserialize, Deserializer, Serializer, de::Error};

            pub(super) fn serialize<S: Serializer>(id: &$id, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(id)
            }

            pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$id, D::Error> {
                $id::parse(&String::deserialize(d)?).map_err(D::Error::custom)
            }
        }
    };
}

uuid_wire!(revision_id, RevisionId);
uuid_wire!(version_id, DocumentVersionId);
uuid_wire!(drafting_id, DraftingEntityId);

mod optional_version {
    use super::{DocumentVersionId, version_id};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Version(#[serde(with = "version_id")] DocumentVersionId);

    pub(super) fn serialize<S: Serializer>(
        id: &Option<DocumentVersionId>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        id.map(Version).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<DocumentVersionId>, D::Error> {
        Ok(Option::<Version>::deserialize(d)?.map(|id| id.0))
    }
}

mod optional_view_id {
    use super::{DrawingViewId, view_id};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct View(#[serde(with = "view_id")] DrawingViewId);

    pub(super) fn serialize<S: Serializer>(
        id: &Option<DrawingViewId>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        id.map(View).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<DrawingViewId>, D::Error> {
        Ok(Option::<View>::deserialize(d)?.map(|id| id.0))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "State")]
enum StateWire {
    Draft,
    Published,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Freshness")]
enum FreshnessWire {
    Current,
    Stale,
    Unavailable,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Sheet")]
enum SheetWire {
    A4,
    A3,
    A2,
    A1,
    A0,
}

/// Sheet furniture and size for the drawing editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paper {
    /// Fixed catalogue size.
    #[serde(with = "SheetWire")]
    pub size: Sheet,
    /// Frame inset in paper millimetres.
    pub frame_inset_mm: f64,
    /// Title block project.
    pub project: String,
    /// Title block author.
    pub author: String,
}

impl From<&SheetSpec> for Paper {
    fn from(sheet: &SheetSpec) -> Self {
        Self {
            size: sheet.size,
            frame_inset_mm: sheet.frame.inset_mm,
            project: sheet.title.project.clone(),
            author: sheet.title.author.clone(),
        }
    }
}

impl From<Paper> for SheetSpec {
    fn from(paper: Paper) -> Self {
        Self {
            size: paper.size,
            frame: SheetFrame {
                inset_mm: paper.frame_inset_mm,
            },
            title: TitleBlock {
                project: paper.project,
                author: paper.author,
            },
        }
    }
}

/// One projection's marker on a sheet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperView {
    /// Projection identity used to move it.
    #[serde(with = "view_id")]
    pub id: DrawingViewId,
    /// Orthographic basis label, absent for a detail.
    pub plane: Option<String>,
    /// Displayed paper/model scale.
    pub scale_denominator: f64,
    /// Authored origin in paper millimetres.
    pub origin: [f64; 2],
}

/// Drawing lifecycle summary and sheet layout at one verified head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingHead {
    /// Expected revision for the next edit.
    #[serde(with = "revision_id")]
    pub revision_id: RevisionId,
    /// Drawing name.
    pub name: String,
    /// Lifecycle state.
    #[serde(with = "StateWire")]
    pub state: State,
    /// Immutable version published by the head, if any.
    #[serde(with = "optional_version")]
    pub version: Option<DocumentVersionId>,
    /// Newest published version, retained across draft edits.
    #[serde(with = "optional_version")]
    pub latest_published: Option<DocumentVersionId>,
    /// Comparison with the requested live model.
    #[serde(with = "FreshnessWire")]
    pub freshness: Freshness,
    /// Sheet furniture on a sheet document.
    pub furniture: Option<Paper>,
    /// Fixed primary projection.
    pub primary: PaperView,
    /// Placed views in document order.
    pub placed: Vec<PaperView>,
    /// Placed sections in document order.
    pub sections: Vec<PaperView>,
    /// Placed details in document order.
    pub details: Vec<PaperView>,
}

impl DrawingHead {
    fn read(revision: &DocumentRevision, freshness: Freshness) -> Result<Self, Refusal> {
        let summary = revision.drawing.spec();
        let marker = |id, plane: Option<&str>, scale_denominator, origin| PaperView {
            id,
            plane: plane.map(str::to_owned),
            scale_denominator,
            origin,
        };
        let primary = &summary.view;
        Ok(Self {
            revision_id: RevisionId::parse(revision.info.revision().as_str())
                .map_err(|_| integrity("the document revision identity is unreadable"))?,
            name: summary.name.clone(),
            state: revision.state,
            version: revision.version,
            latest_published: revision.latest_published,
            freshness,
            furniture: revision.drawing.sheet().map(Paper::from),
            primary: marker(
                primary.id,
                Some(primary.plane.as_str()),
                primary.scale_denominator,
                primary.paper_origin_mm,
            ),
            placed: revision
                .drawing
                .views()
                .iter()
                .map(|view| {
                    marker(
                        view.id,
                        Some(view.plane.as_str()),
                        view.scale_denominator,
                        view.paper_origin_mm,
                    )
                })
                .collect(),
            sections: revision
                .drawing
                .sections()
                .iter()
                .map(|section| {
                    marker(
                        section.id,
                        Some(section.plane.as_str()),
                        section.scale_denominator,
                        section.paper_origin_mm,
                    )
                })
                .collect(),
            details: revision
                .drawing
                .details()
                .iter()
                .map(|detail| {
                    marker(
                        detail.id,
                        None,
                        detail.scale_denominator,
                        detail.paper_origin_mm,
                    )
                })
                .collect(),
        })
    }
}

/// One immutable published version and the source revision it archives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawingVersion {
    /// Published version identity.
    #[serde(with = "version_id")]
    pub id: DocumentVersionId,
    /// Archived model revision.
    #[serde(with = "revision_id")]
    pub source_revision_id: RevisionId,
}

/// Changes made by the native drawing and sheet windows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DrawingChange {
    /// Publishes the loaded head as a new version.
    Publish,
    /// Updates selected placements.
    MoveViews(Vec<ViewOrigin>),
    /// Applies a sheet, or removes it when absent.
    Sheet(Option<Paper>),
}

/// One document edit with the revision the user reviewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditDrawing {
    /// Document directory.
    pub directory: PathBuf,
    /// Revision the user loaded.
    #[serde(with = "revision_id")]
    pub expected: RevisionId,
    /// Acting profile when supplied by the client.
    pub actor: Option<String>,
    /// Requested edit.
    pub change: DrawingChange,
}

/// Export of one exact published version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrawingExport {
    /// Document directory.
    pub directory: PathBuf,
    /// Version to reopen.
    #[serde(with = "version_id")]
    pub version: DocumentVersionId,
    /// Output format.
    pub format: Format,
    /// New file path.
    pub destination: PathBuf,
}

/// Summary row shown in the project Drawing Document Manager (#847).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawingSummary {
    /// Directory holding the `DocumentStore`.
    pub directory: PathBuf,
    /// Drawing title.
    pub name: String,
    /// Classification (SinglePart, Assembly, GeneralArrangement).
    pub kind: DrawingKind,
    /// Sheet size token (`a4`..`a0`), if laid on a sheet.
    pub sheet_size: Option<String>,
    /// Draft or published head state.
    #[serde(with = "StateWire")]
    pub state: State,
    /// Freshness relative to the current model store head.
    #[serde(with = "FreshnessWire")]
    pub freshness: Freshness,
    /// Newest published version, if any.
    #[serde(with = "optional_version")]
    pub latest_published: Option<DocumentVersionId>,
    /// Number of views (primary + placed).
    pub view_count: usize,
    /// Number of section views.
    pub section_count: usize,
    /// Number of detail views.
    pub detail_count: usize,
    /// Number of tables inserted on the sheet.
    pub table_count: usize,
    /// Number of model members drawn in the document.
    pub member_count: usize,
}

/// Request to create a new project drawing from selected parts, an assembly or the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateDrawingRequest {
    /// Engineering model store directory.
    pub store: PathBuf,
    /// Acting user identity when supplied.
    pub actor: Option<String>,
    /// Drawing title.
    pub name: String,
    /// Drawing classification.
    pub kind: DrawingKind,
    /// Optional assembly label for assembly drawings.
    pub assembly_name: Option<String>,
    /// Selected model elements; empty selects all straight members in the model (up to cap).
    #[serde(with = "crate::view::identity::list")]
    pub element_ids: Vec<ElementId>,
    /// Primary projection plane (`front`, `top` or `right`).
    pub plane: String,
    /// Fixed paper catalogue size.
    #[serde(with = "SheetWire")]
    pub sheet_size: Sheet,
    /// Optional explicit scale denominator; `None` chooses a clean standard scale that fits.
    pub scale_denominator: Option<f64>,
    /// Title block project field.
    pub project: String,
    /// Title block author field.
    pub author: String,
    /// Whether to add a second orthogonal projection view (e.g. Top view below Front).
    pub include_second_view: bool,
    /// Whether to insert a live Part List table in the top-right corner of the sheet.
    pub include_part_list: bool,
}

/// Kind of view rendered on the 2D drawing canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanvasViewKind {
    /// The fixed primary projection.
    Primary,
    /// An additional orthographic projection.
    Placed,
    /// A half-space section view with cut contour.
    Section,
    /// A magnified circular detail view.
    Detail,
}

/// One projected edge segment on the 2D canvas, tagged with its owning model element.
/// Wire classification of one projected steel edge (Tekla line types + fillet/radius lines).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeLineKind {
    /// Sharp visible outer/front edge.
    #[default]
    Visible,
    /// Sharp edge hidden behind another part in the view.
    Hidden,
    /// Sharp edge hidden behind the part's own nearer face (e.g. I-beam web behind flange).
    OwnHidden,
    /// Smooth fillet / inner-contour radius tessellation line.
    Fillet,
}

/// One projected steel edge ready for 2D canvas rendering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasEdge {
    /// Owning model element identity.
    #[serde(with = "crate::view::identity")]
    pub element_id: ElementId,
    /// Endpoints in paper millimetres (Y-up).
    pub paper_mm: [[f64; 2]; 2],
    /// Legacy boolean flag mirroring `category != Visible`.
    #[serde(default)]
    pub hidden: bool,
    /// Tekla-style line classification (`Visible`, `Hidden`, `OwnHidden`, `Fillet`).
    #[serde(default)]
    pub category: EdgeLineKind,
}

/// One projected structural grid line on a 2D drawing view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasGridLine {
    /// Axis label shown inside the circular bubble (for example `1`, `2`, `А`, `Б`).
    pub label: String,
    /// Axis direction token (`vertical` or `horizontal` on paper).
    pub axis: String,
    /// Start point in paper mm (Y-up).
    pub a_paper_mm: [f64; 2],
    /// End point in paper mm (Y-up).
    pub b_paper_mm: [f64; 2],
    /// Coordinate along the perpendicular axis in model mm (for auto grid dimensions).
    pub model_coord_mm: f64,
}

/// One resolved view ready for interactive rendering in the 2D Drawing Editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasView {
    /// Stable view identity.
    #[serde(with = "view_id")]
    pub id: DrawingViewId,
    /// View category.
    pub kind: CanvasViewKind,
    /// Orthographic plane token (`front`, `top`, `right`), absent for details.
    pub plane: Option<String>,
    /// Section cut coordinate along depth axis in model mm, when `kind == Section`.
    pub cut_mm: Option<f64>,
    /// Section kept side (`positive` or `negative`), when `kind == Section`.
    pub cut_side: Option<String>,
    /// Parent view identity for detail views.
    #[serde(with = "optional_view_id")]
    pub parent_id: Option<DrawingViewId>,
    /// Detail circle centre in parent paper mm.
    pub detail_center_mm: Option<[f64; 2]>,
    /// Detail circle radius in parent paper mm.
    pub detail_radius_mm: Option<f64>,
    /// Scale denominator (`1:N`).
    pub scale_denominator: f64,
    /// Authored origin in paper mm (Y-up).
    pub origin: [f64; 2],
    /// Optional view title.
    pub title: Option<String>,
    /// Resolved projected edges in paper mm (Y-up).
    pub edges: Vec<CanvasEdge>,
    /// Projected structural grid lines in paper mm (Y-up).
    #[serde(default)]
    pub grid_lines: Vec<CanvasGridLine>,
    /// Closed section cut contours in paper mm (Y-up).
    pub cut_contours: Vec<Vec<[f64; 2]>>,
    /// Mapped detail region ring `(center, radius)` in paper mm.
    pub detail_ring: Option<([f64; 2], f64)>,
    /// Tight paper bounding box `[min_x, min_y, max_x, max_y]`.
    pub bounds_mm: Option<[f64; 4]>,
}

/// Primary associative dimension resolved from the pinned source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasDimension {
    /// Projected anchor points in paper mm.
    pub anchors_paper_mm: [[f64; 2]; 2],
    /// Dimension line endpoints in paper mm.
    pub line_paper_mm: [[f64; 2]; 2],
    /// Measured model-unit label text.
    pub label_mm: String,
}

/// Engineering summary of one model element present in the drawing (for smart part marks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasPartInfo {
    /// Element identity.
    #[serde(with = "crate::view::identity")]
    pub id: ElementId,
    /// Approved numbering mark, if any.
    pub mark: Option<String>,
    /// Element name.
    pub name: String,
    /// Profile designation.
    pub profile: String,
    /// Material name.
    pub material: String,
    /// Physical length in mm, when applicable.
    pub length_mm: Option<f64>,
    /// Mass in kg, when known.
    pub mass_kg: Option<f64>,
}

/// Formats a part mark string by joining the selected composable `MarkElement`s.
pub fn format_part_mark_elements(part: &CanvasPartInfo, elements: &[MarkElement]) -> String {
    let mut tokens: Vec<String> = Vec::new();
    for elem in elements {
        let piece: Option<String> = match elem {
            MarkElement::Position => part
                .mark
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| (!part.name.is_empty()).then(|| part.name.clone())),
            MarkElement::Name => (!part.name.is_empty()).then(|| part.name.clone()),
            MarkElement::Profile => (!part.profile.is_empty()).then(|| part.profile.clone()),
            MarkElement::Material => (!part.material.is_empty()).then(|| part.material.clone()),
            MarkElement::Length => part.length_mm.map(|l| format!("L={l:.0}")),
            MarkElement::Mass => part.mass_kg.map(|m| format!("{m:.1}kg")),
        };
        if let Some(val) = piece
            && !tokens.iter().any(|t| t == &val)
        {
            tokens.push(val);
        }
    }
    tokens.join(" - ")
}

/// Generates real, draggable and editable `ViewDimension` items for a drawing view:
/// grid-to-grid chains (`auto-grid-*`) and/or overall bounding dimensions (`auto-overall-*`).
pub fn generate_auto_dimensions(
    view: &CanvasView,
    cfg: &ViewDisplaySettings,
    include_grids: bool,
    include_overall: bool,
) -> Vec<ViewDimension> {
    let mut out = Vec::new();
    let vtag = view.id.to_string();
    let short = vtag.get(..8).unwrap_or(&vtag);
    let make_dim = |id: String,
                    orientation: DimOrientation,
                    a_paper: [f64; 2],
                    b_paper: [f64; 2],
                    offset_mm: f64| ViewDimension {
        id,
        view_id: view.id,
        orientation,
        from_rel_mm: [a_paper[0] - view.origin[0], a_paper[1] - view.origin[1]],
        to_rel_mm: [b_paper[0] - view.origin[0], b_paper[1] - view.origin[1]],
        vertex_rel_mm: None,
        offset_mm,
        decimal_places: 0,
        prefix: String::new(),
        suffix: String::new(),
        units: DimUnits::Millimetres,
        arrow_style: cfg.auto_dims.arrow_style,
        text_height_mm: 2.6,
        text_placement: DimTextPlacement::Above,
        show_value: true,
        override_text: String::new(),
        fixed: false,
    };

    if include_grids && cfg.show_grids {
        let bubble_clear = match cfg.grid_bubbles {
            GridBubbleMode::None => 0.0,
            _ => 7.5,
        };
        let mut v_axes: Vec<&CanvasGridLine> = view
            .grid_lines
            .iter()
            .filter(|g| g.axis == "vertical")
            .collect();
        v_axes.sort_by(|a, b| a.a_paper_mm[0].total_cmp(&b.a_paper_mm[0]));
        for (i, pair) in v_axes.windows(2).enumerate() {
            if let [g0, g1] = pair {
                let span_mm = (g1.model_coord_mm - g0.model_coord_mm).abs();
                if span_mm >= 1.0 {
                    let a_start = [g0.b_paper_mm[0], g0.b_paper_mm[1] + bubble_clear];
                    let b_start = [g1.b_paper_mm[0], g1.b_paper_mm[1] + bubble_clear];
                    out.push(make_dim(
                        format!("auto-grid-h-{short}-{i}"),
                        DimOrientation::Horizontal,
                        a_start,
                        b_start,
                        cfg.auto_dims.offset_mm.max(6.0),
                    ));
                }
            }
        }
        let mut h_axes: Vec<&CanvasGridLine> = view
            .grid_lines
            .iter()
            .filter(|g| g.axis == "horizontal")
            .collect();
        h_axes.sort_by(|a, b| a.a_paper_mm[1].total_cmp(&b.a_paper_mm[1]));
        for (i, pair) in h_axes.windows(2).enumerate() {
            if let [g0, g1] = pair {
                let span_mm = (g1.model_coord_mm - g0.model_coord_mm).abs();
                if span_mm >= 1.0 {
                    let a_start = [g0.a_paper_mm[0] - bubble_clear, g0.a_paper_mm[1]];
                    let b_start = [g1.a_paper_mm[0] - bubble_clear, g1.a_paper_mm[1]];
                    out.push(make_dim(
                        format!("auto-grid-v-{short}-{i}"),
                        DimOrientation::Vertical,
                        a_start,
                        b_start,
                        -cfg.auto_dims.offset_mm.max(6.0),
                    ));
                }
            }
        }
    }

    if include_overall && let Some([bx0, by0, bx1, by1]) = view.bounds_mm {
        let span_x = (bx1 - bx0) * view.scale_denominator;
        let span_y = (by1 - by0) * view.scale_denominator;
        let bubble_pad = if cfg.show_grids && cfg.grid_bubbles != GridBubbleMode::None {
            8.5
        } else {
            0.0
        };
        let off = cfg.auto_dims.offset_mm.max(8.0)
            + if cfg.show_grids {
                cfg.grid_extension_mm + bubble_pad
            } else {
                0.0
            };
        if span_x >= 10.0 {
            out.push(make_dim(
                format!("auto-overall-h-{short}"),
                DimOrientation::Horizontal,
                [bx0, by0],
                [bx1, by0],
                -off,
            ));
        }
        if span_y >= 10.0 {
            out.push(make_dim(
                format!("auto-overall-v-{short}"),
                DimOrientation::Vertical,
                [bx1, by0],
                [bx1, by1],
                off,
            ));
        }
    }
    out
}

/// One drafting layer exposed to the 2D Drawing Editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasLayer {
    /// Layer identity.
    #[serde(with = "drafting_id")]
    pub id: DraftingEntityId,
    /// Layer name.
    pub name: String,
    /// Visibility toggle.
    pub visible: bool,
}

/// One drafting entity exposed to the 2D Drawing Editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanvasDrafting {
    /// Entity identity.
    #[serde(with = "drafting_id")]
    pub id: DraftingEntityId,
    /// Wire kind token (`line`, `rectangle`, `circle`, `text`, ...).
    pub kind: String,
    /// Layer identity.
    #[serde(with = "drafting_id")]
    pub layer: DraftingEntityId,
    /// Line type token (`continuous`, `dashed`, `dotted`, `dashdot`).
    pub line_type: String,
    /// Flat paper coordinates.
    pub coordinates: Vec<f64>,
    /// Optional string payload (`text`, `pattern`, `symbol`).
    pub payload: Option<String>,
}

/// Complete resolved drawing workspace state returned to the interactive 2D Drawing Editor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingCanvas {
    /// Document directory.
    pub directory: PathBuf,
    /// Verified document head metadata and sheet furniture.
    pub head: DrawingHead,
    /// Primary associative dimension when resolved.
    pub primary_dimension: Option<CanvasDimension>,
    /// All resolved views (primary, placed, sections, details).
    pub views: Vec<CanvasView>,
    /// Metadata for every part in the drawing (marks, profiles, materials).
    pub parts: Vec<CanvasPartInfo>,
    /// Document drafting layers.
    pub layers: Vec<CanvasLayer>,
    /// Document drafting entities.
    pub drafting: Vec<CanvasDrafting>,
    /// Extended interactive annotations, section traces and tables.
    pub extras: DrawingExtras,
    /// Published versions in journal order.
    pub versions: Vec<DrawingVersion>,
}

/// Editable view specification sent from the UI to commit via `DocumentEdit::Views`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditableView {
    /// Existing or fresh view identity (if `None`, the worker allocates a UUIDv7).
    #[serde(with = "optional_view_id")]
    pub id: Option<DrawingViewId>,
    /// Projection plane token (`front`, `top`, `right`).
    pub plane: String,
    /// Paper/model scale denominator.
    pub scale_denominator: f64,
    /// Paper origin in mm.
    pub origin: [f64; 2],
    /// Optional view title.
    pub title: Option<String>,
    /// When true, `origin` is treated as the desired paper-mm centre of the view's projected
    /// bounding box rather than model `(0, 0)`.
    #[serde(default)]
    pub center_at_origin: bool,
}

/// Editable section specification sent from the UI to commit via `DocumentEdit::Views`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditableSection {
    /// Existing or fresh section identity.
    #[serde(with = "optional_view_id")]
    pub id: Option<DrawingViewId>,
    /// Projection plane token (`front`, `top`, `right`).
    pub plane: String,
    /// Cut coordinate along the basis's depth axis in model mm.
    pub cut_mm: f64,
    /// Visible half-space (`positive` or `negative`).
    pub side: String,
    /// Paper/model scale denominator.
    pub scale_denominator: f64,
    /// Paper origin in mm.
    pub origin: [f64; 2],
    /// Optional section title.
    pub title: Option<String>,
    /// When true, `origin` is treated as the desired paper-mm centre of the section's projected
    /// bounding box rather than model `(0, 0)`.
    #[serde(default)]
    pub center_at_origin: bool,
}

/// Editable detail specification sent from the UI to commit via `DocumentEdit::Views`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditableDetail {
    /// Existing or fresh detail identity.
    #[serde(with = "optional_view_id")]
    pub id: Option<DrawingViewId>,
    /// Parent view identity (primary or placed view).
    #[serde(with = "view_id")]
    pub parent: DrawingViewId,
    /// Detail circle centre in parent paper mm.
    pub center_paper_mm: [f64; 2],
    /// Detail circle radius in parent paper mm.
    pub radius_mm: f64,
    /// Paper/model scale denominator.
    pub scale_denominator: f64,
    /// Paper origin in mm.
    pub origin: [f64; 2],
    /// Optional detail title.
    pub title: Option<String>,
}

/// Request to replace a document's placed views, sections and details (and optional extras).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveDrawingViews {
    /// Document directory.
    pub directory: PathBuf,
    /// Optional live model store for freshness reporting.
    pub model_store: Option<PathBuf>,
    /// Expected head revision.
    #[serde(with = "revision_id")]
    pub expected: RevisionId,
    /// Acting profile when supplied.
    pub actor: Option<String>,
    /// Replacement placed views.
    pub views: Vec<EditableView>,
    /// Replacement sections.
    pub sections: Vec<EditableSection>,
    /// Replacement details.
    pub details: Vec<EditableDetail>,
    /// Optional updated extras saved alongside the commit (for example section callouts).
    pub extras: Option<DrawingExtras>,
}

/// Request to replace a document's drafting layers and entities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveDrawingDrafting {
    /// Document directory.
    pub directory: PathBuf,
    /// Optional live model store for freshness reporting.
    pub model_store: Option<PathBuf>,
    /// Expected head revision.
    #[serde(with = "revision_id")]
    pub expected: RevisionId,
    /// Acting profile when supplied.
    pub actor: Option<String>,
    /// Replacement layers.
    pub layers: Vec<CanvasLayer>,
    /// Replacement drafting entities.
    pub drafting: Vec<CanvasDrafting>,
}

/// Request to save `DrawingExtras` (dimensions, leader marks, callouts, tables).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveDrawingExtras {
    /// Document directory.
    pub directory: PathBuf,
    /// Optional live model store for freshness and live table evaluation.
    pub model_store: Option<PathBuf>,
    /// Updated extras payload.
    pub extras: DrawingExtras,
    /// When true, re-evaluates all non-custom tables in `extras` from the pinned source.
    pub refresh_tables: bool,
}

/// Request to refresh a drawing's pinned model source to the current model store head.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshDrawingRequest {
    /// Document directory.
    pub directory: PathBuf,
    /// Live model store directory.
    pub model_store: PathBuf,
    /// Expected head revision.
    #[serde(with = "revision_id")]
    pub expected: RevisionId,
    /// Acting profile when supplied.
    pub actor: Option<String>,
}

/// Request to export the full extended drawing sheet (including tables, dimensions and marks).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrawingSheetExport {
    /// Document directory.
    pub directory: PathBuf,
    /// Expected revision if publishing before export.
    #[serde(with = "revision_id")]
    pub expected: RevisionId,
    /// Acting profile when supplied.
    pub actor: Option<String>,
    /// Output format (`Svg` or `Pdf`).
    pub format: Format,
    /// Destination file path.
    pub destination: PathBuf,
    /// If true, publishes the current draft head before exporting.
    pub publish_first: bool,
}

/// Reads a document and its optional live-model comparison in the worker.
pub fn drawing_at(
    worker: &Path,
    directory: PathBuf,
    model_store: Option<PathBuf>,
    control: &Control,
) -> Result<DrawingHead, Failure> {
    match exchange(
        worker,
        Request::InspectDrawing {
            directory,
            model_store,
        },
        Some(control),
    )? {
        (Reply::DrawingHead(head), bundle) if bundle.is_empty() => Ok(*head),
        _ => Err(malformed()),
    }
}

/// Lists published drawing versions in journal order through the worker.
pub fn drawing_versions_at(
    worker: &Path,
    directory: PathBuf,
    control: &Control,
) -> Result<Vec<DrawingVersion>, Failure> {
    match exchange(
        worker,
        Request::DrawingVersions { directory },
        Some(control),
    )? {
        (Reply::DrawingVersions(versions), bundle) if bundle.is_empty() => Ok(versions),
        _ => Err(malformed()),
    }
}

/// Commits a drawing edit and returns the verified resulting head.
pub fn edit_drawing_at(
    worker: &Path,
    request: EditDrawing,
    control: &Control,
) -> Result<DrawingHead, Failure> {
    match exchange(worker, Request::EditDrawing(request), Some(control))? {
        (Reply::DrawingHead(head), bundle) if bundle.is_empty() => Ok(*head),
        _ => Err(unknown_outcome()),
    }
}

/// Exports an immutable drawing through the worker and reports the byte count.
pub fn export_drawing_at(
    worker: &Path,
    request: DrawingExport,
    control: &Control,
) -> Result<usize, Failure> {
    match exchange(worker, Request::ExportDrawing(request), Some(control))? {
        (Reply::DrawingExported(bytes), bundle) if bundle.is_empty() => Ok(bytes),
        _ => Err(unknown_outcome()),
    }
}

/// Lists every drawing document under `<store>/drawings/` with live freshness status.
pub fn list_project_drawings_at(
    worker: &Path,
    store: PathBuf,
    control: &Control,
) -> Result<Vec<DrawingSummary>, Failure> {
    match exchange(
        worker,
        Request::ListProjectDrawings { store },
        Some(control),
    )? {
        (Reply::ProjectDrawings(list), bundle) if bundle.is_empty() => Ok(list),
        _ => Err(malformed()),
    }
}

/// Creates a new project drawing and returns its resolved 2D editor canvas.
pub fn create_drawing_at(
    worker: &Path,
    request: CreateDrawingRequest,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(
        worker,
        Request::CreateDrawing(Box::new(request)),
        Some(control),
    )? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(unknown_outcome()),
    }
}

/// Opens a drawing document and resolves all views, parts, marks and extras for 2D editing.
pub fn open_drawing_at(
    worker: &Path,
    directory: PathBuf,
    model_store: Option<PathBuf>,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(
        worker,
        Request::OpenDrawing {
            directory,
            model_store,
        },
        Some(control),
    )? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(malformed()),
    }
}

/// Refreshes a drawing from the live model head and updates live tables.
pub fn refresh_drawing_at(
    worker: &Path,
    request: RefreshDrawingRequest,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(worker, Request::RefreshDrawing(request), Some(control))? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(unknown_outcome()),
    }
}

/// Commits updated views, sections and details to the drawing document.
pub fn save_drawing_views_at(
    worker: &Path,
    request: SaveDrawingViews,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(
        worker,
        Request::SaveDrawingViews(Box::new(request)),
        Some(control),
    )? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(unknown_outcome()),
    }
}

/// Commits updated drafting layers and entities to the drawing document.
pub fn save_drawing_drafting_at(
    worker: &Path,
    request: SaveDrawingDrafting,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(
        worker,
        Request::SaveDrawingDrafting(Box::new(request)),
        Some(control),
    )? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(unknown_outcome()),
    }
}

/// Saves interactive drawing extras (dimensions, marks, callouts, tables).
pub fn save_drawing_extras_at(
    worker: &Path,
    request: SaveDrawingExtras,
    control: &Control,
) -> Result<DrawingCanvas, Failure> {
    match exchange(
        worker,
        Request::SaveDrawingExtras(Box::new(request)),
        Some(control),
    )? {
        (Reply::DrawingCanvas(canvas), bundle) if bundle.is_empty() => Ok(*canvas),
        _ => Err(unknown_outcome()),
    }
}

/// Publishes (when requested) and exports the full extended sheet to SVG or PDF.
pub fn export_drawing_sheet_at(
    worker: &Path,
    request: DrawingSheetExport,
    control: &Control,
) -> Result<usize, Failure> {
    match exchange(worker, Request::ExportDrawingSheet(request), Some(control))? {
        (Reply::DrawingExported(bytes), bundle) if bundle.is_empty() => Ok(bytes),
        _ => Err(unknown_outcome()),
    }
}

/// Removes a project drawing directory from `<store>/drawings/`.
pub fn delete_drawing_at(
    worker: &Path,
    store: PathBuf,
    directory: PathBuf,
    control: &Control,
) -> Result<(), Failure> {
    match exchange(
        worker,
        Request::DeleteDrawing { store, directory },
        Some(control),
    )? {
        (Reply::DrawingDeleted, bundle) if bundle.is_empty() => Ok(()),
        _ => Err(unknown_outcome()),
    }
}

pub(super) fn inspect(
    directory: &Path,
    model_store: Option<&Path>,
) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = DocumentStore::open(directory)?;
    let (head, freshness) = inspect_drawing(&store, model_store)?;
    Ok((
        Reply::DrawingHead(Box::new(DrawingHead::read(&head, freshness)?)),
        Vec::new(),
    ))
}

pub(super) fn versions(directory: &Path) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = DocumentStore::open(directory)?;
    let entries = read_versions(&store)?;
    Ok((Reply::DrawingVersions(entries), Vec::new()))
}

fn read_versions(store: &DocumentStore) -> Result<Vec<DrawingVersion>, Refusal> {
    published_drawings(store)?
        .iter()
        .map(|entry| {
            Ok(DrawingVersion {
                id: entry
                    .version
                    .ok_or_else(|| integrity("published version identity is missing"))?,
                source_revision_id: entry.source.pin().revision,
            })
        })
        .collect()
}

fn doc_context(expected: ExpectedBase, actor: Option<&str>) -> Result<DocumentContext, Refusal> {
    Ok(DocumentContext {
        expected,
        revision: fresh_id()?,
        operation: OpId::from_uuid(fresh_id()?),
        actor: match actor {
            Some(actor) => ActorId::parse(actor)
                .map_err(|_| Refusal::new(ErrorCode::InvalidArgument, "actor id must be UUIDv7"))?,
            None => ActorId::from_uuid(fresh_id()?),
        },
    })
}

pub(super) fn commit(request: EditDrawing) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = DocumentStore::open(&request.directory)?;
    let context = doc_context(
        ExpectedBase::Revision(session::pipeline::host_uuid(&request.expected.to_string())?),
        request.actor.as_deref(),
    )?;
    let edit = match request.change {
        DrawingChange::Publish => DocumentEdit::Publish(DocumentVersionId::from_uuid(fresh_id()?)),
        DrawingChange::MoveViews(origins) => DocumentEdit::Origins(origins),
        DrawingChange::Sheet(Some(paper)) => DocumentEdit::SetSheet(paper.into()),
        DrawingChange::Sheet(None) => DocumentEdit::RemoveSheet,
    };
    let head = edit_drawing(&store, context, edit)?;
    Ok((
        Reply::DrawingHead(Box::new(DrawingHead::read(&head, Freshness::Unknown)?)),
        Vec::new(),
    ))
}

pub(super) fn export(request: &DrawingExport) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = DocumentStore::open(&request.directory)?;
    let drawing = resolve_published(&store, request.version)?;
    let count = drawing.export(
        request.format,
        None,
        &request.destination,
        DrawingFont::default(),
    )?;
    Ok((Reply::DrawingExported(count), Vec::new()))
}

pub(super) fn list_project_drawings(store_path: &Path) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let root = store_path.join("drawings");
    let mut entries = Vec::new();
    let read_dir = match std::fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Reply::ProjectDrawings(entries), Vec::new()));
        }
        Err(_) => {
            return Err(Refusal::new(
                ErrorCode::BackendUnavailable,
                "could not read project drawings folder",
            ));
        }
    };
    for entry in read_dir.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(doc_store) = DocumentStore::open(&dir) else {
            continue;
        };
        let Ok((head, freshness)) = inspect_drawing(&doc_store, Some(store_path)) else {
            continue;
        };
        let extras = DrawingExtras::load(&dir).unwrap_or_default();
        let spec = head.drawing.spec();
        entries.push(DrawingSummary {
            directory: dir,
            name: spec.name.clone(),
            kind: extras.kind,
            sheet_size: head.drawing.sheet().map(|s| s.size.as_str().to_owned()),
            state: head.state,
            freshness,
            latest_published: head.latest_published,
            view_count: 1 + head.drawing.views().len(),
            section_count: head.drawing.sections().len(),
            detail_count: head.drawing.details().len(),
            table_count: extras.tables.len(),
            member_count: all_drawing_elements(&head.drawing, &extras).len(),
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((Reply::ProjectDrawings(entries), Vec::new()))
}

fn sanitize_drawing_label(raw: &str, fallback: &str) -> String {
    let clean = sanitize_overlay_text(raw.trim());
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(60).collect()
    }
}

fn pick_anchors_and_bounds(
    snapshot: &beamcraft_engine::ViewSnapshot,
    member: ElementId,
    subjects: &[ElementId],
    plane: Plane,
) -> Result<([FeatureId; 2], [f64; 4]), Refusal> {
    let features = list_features(snapshot, &member).map_err(|_| {
        Refusal::new(
            ErrorCode::InvalidArgument,
            "selected primary element has no drawable member vertices",
        )
    })?;
    let mut vertices: Vec<(FeatureId, [f64; 2])> = Vec::new();
    for id in features {
        if id.kind() != FeatureKind::Vertex {
            continue;
        }
        if let Ok(found) = lookup_feature(snapshot, &id.to_string())
            && let FeatureGeometry::Vertex { position } = found.world
        {
            let p2 = match plane {
                Plane::Front => [position[0], position[2]],
                Plane::Top => [position[0], position[1]],
                Plane::Right => [position[1], position[2]],
            };
            vertices.push((id, p2));
        }
    }
    // Choose the two vertices with maximum projected distance so the default associative
    // dimension measures the primary member's overall span without collapsing.
    let mut best_pair: Option<(FeatureId, FeatureId, f64)> = None;
    for (i, (id_a, pa)) in vertices.iter().enumerate() {
        for (id_b, pb) in vertices.iter().skip(i + 1) {
            let d = (pb[0] - pa[0]).hypot(pb[1] - pa[1]);
            if d > 1.0 && best_pair.as_ref().is_none_or(|(_, _, best_d)| d > *best_d) {
                best_pair = Some((id_a.clone(), id_b.clone(), d));
            }
        }
    }
    let Some((anchor_a, anchor_b, _)) = best_pair else {
        return Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "primary member has no distinct projected vertices on the chosen plane",
        ));
    };

    // Collective projected model bounds across primary + subjects.
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for id in std::iter::once(member).chain(subjects.iter().copied()) {
        if let Some(el) = snapshot.element(&id) {
            let b = el.full.world_bounds;
            for x in [b.min[0], b.max[0]] {
                for y in [b.min[1], b.max[1]] {
                    for z in [b.min[2], b.max[2]] {
                        let [px, py] = match plane {
                            Plane::Front => [x, z],
                            Plane::Top => [x, y],
                            Plane::Right => [y, z],
                        };
                        low[0] = low[0].min(px);
                        low[1] = low[1].min(py);
                        high[0] = high[0].max(px);
                        high[1] = high[1].max(py);
                    }
                }
            }
        }
    }
    if !low[0].is_finite() {
        low = [0.0, 0.0];
        high = [1000.0, 1000.0];
    }
    Ok(([anchor_a, anchor_b], [low[0], low[1], high[0], high[1]]))
}

fn choose_standard_scale(model_span: [f64; 2], target_paper_mm: [f64; 2]) -> f64 {
    let standards = [
        1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 40.0, 50.0, 75.0, 100.0, 150.0, 200.0, 250.0,
        500.0,
    ];
    let needed_x = model_span[0].max(1.0) / target_paper_mm[0].max(20.0);
    let needed_y = model_span[1].max(1.0) / target_paper_mm[1].max(20.0);
    let needed = needed_x.max(needed_y);
    standards
        .iter()
        .copied()
        .find(|&s| s >= needed)
        .unwrap_or_else(|| needed.ceil().clamp(1.0, 1000.0))
}

fn drawing_folder_name(name: &str, id: DrawingId) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    let short_id = id.to_string();
    let suffix = short_id.get(..8).unwrap_or(&short_id);
    if trimmed.is_empty() {
        format!("drawing-{suffix}")
    } else {
        let prefix: String = trimmed.chars().take(32).collect();
        format!("{prefix}-{suffix}")
    }
}

fn populate_table_from_store(
    table: &mut DrawingTable,
    inspection: &crate::plate::Inspection,
    assembly_views: &[crate::assembly::AssemblyView],
    attr_model: Option<&crate::attribute::AttrModel>,
    stored_schedules: &[crate::schedules::StoredSchedule],
    drawing_elements: &[ElementId],
) -> Result<(), Refusal> {
    let preset = match &table.source {
        DrawingTableSource::PartList => TablePreset::PartList,
        DrawingTableSource::MaterialSummary => TablePreset::MaterialSummary,
        DrawingTableSource::AssemblyList => TablePreset::AssemblyList,
        DrawingTableSource::Schedule { name } => TablePreset::Schedule { name: name.clone() },
        DrawingTableSource::Custom => return Ok(()),
    };
    let scope = match table.scope {
        DrawingTableScope::DrawingElements => Some(drawing_elements),
        DrawingTableScope::WholeModel => None,
    };
    let data = evaluate_table(
        inspection,
        assembly_views,
        attr_model,
        stored_schedules,
        &preset,
        scope,
    )?;
    if table.title.is_empty() {
        table.title = data.title;
    }
    table.headers = data.headers;
    table.rows = data.rows;
    table.totals = data.totals;
    if table.col_widths_mm.len() != table.headers.len() {
        table.col_widths_mm =
            DrawingTable::default_widths(&table.headers, &table.rows, table.text_height_mm);
    }
    Ok(())
}

fn collective_bounds(
    snapshot: &beamcraft_engine::ViewSnapshot,
    elements: &[ElementId],
    plane: Plane,
) -> [f64; 4] {
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for id in elements {
        if let Some(el) = snapshot.element(id) {
            let b = el.full.world_bounds;
            for x in [b.min[0], b.max[0]] {
                for y in [b.min[1], b.max[1]] {
                    for z in [b.min[2], b.max[2]] {
                        let [px, py] = match plane {
                            Plane::Front => [x, z],
                            Plane::Top => [x, y],
                            Plane::Right => [y, z],
                        };
                        low[0] = low[0].min(px);
                        low[1] = low[1].min(py);
                        high[0] = high[0].max(px);
                        high[1] = high[1].max(py);
                    }
                }
            }
        }
    }
    if !low[0].is_finite() {
        [0.0, 0.0, 1000.0, 1000.0]
    } else {
        [low[0], low[1], high[0], high[1]]
    }
}

fn placeholder_anchors(member: ElementId) -> Result<[FeatureId; 2], Refusal> {
    let a = FeatureId::parse(&format!("fid1:{member}:member:v.x0.y0.z0"))
        .map_err(|_| Refusal::new(ErrorCode::IntegrityError, "placeholder anchor failed"))?;
    let b = FeatureId::parse(&format!("fid1:{member}:member:v.x1.y0.z0"))
        .map_err(|_| Refusal::new(ErrorCode::IntegrityError, "placeholder anchor failed"))?;
    Ok([a, b])
}

pub(super) fn create_drawing(request: CreateDrawingRequest) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.store)?;
    let inspection = inspect_model(&store)?;
    let valid_members: BTreeSet<ElementId> =
        inspection.members.iter().map(|m| m.authored.id).collect();
    let valid_plates: BTreeSet<ElementId> =
        inspection.plates.iter().map(|p| p.authored.id).collect();

    let requested_parts: Vec<ElementId> = if request.element_ids.is_empty() {
        inspection
            .members
            .iter()
            .map(|m| m.authored.id)
            .chain(inspection.plates.iter().map(|p| p.authored.id))
            .take(256)
            .collect()
    } else {
        let mut seen = BTreeSet::new();
        request
            .element_ids
            .iter()
            .copied()
            .filter(|id| {
                (valid_members.contains(id) || valid_plates.contains(id)) && seen.insert(*id)
            })
            .take(256)
            .collect()
    };

    if requested_parts.is_empty() {
        return Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "model or selection contains no beams, columns or plates to draw",
        ));
    }

    let selected_members: Vec<ElementId> = requested_parts
        .iter()
        .copied()
        .filter(|id| valid_members.contains(id))
        .collect();
    let selected_plates: Vec<ElementId> = requested_parts
        .iter()
        .copied()
        .filter(|id| valid_plates.contains(id))
        .collect();

    let (primary, subjects, extra_part_ids, plate_only) =
        if let Some((&first_member, rest_members)) = selected_members.split_first() {
            let cap = MAX_SUBJECTS.min(rest_members.len());
            let doc_subjects: Vec<ElementId> = rest_members.iter().copied().take(cap).collect();
            let mut extras_parts: Vec<ElementId> = rest_members.iter().copied().skip(cap).collect();
            extras_parts.extend(selected_plates.iter().copied());
            (first_member, doc_subjects, extras_parts, false)
        } else {
            // Plate-only drawing (for example a single-part plate drawing): keep a distinct
            // placeholder member id for the frozen D01 codec while rendering only the plate(s).
            let placeholder = ElementId::from_uuid(fresh_id()?);
            (placeholder, Vec::new(), selected_plates, true)
        };

    let plane = Plane::parse(&request.plane).ok_or_else(|| {
        Refusal::new(
            ErrorCode::InvalidArgument,
            "plane must be front, top or right",
        )
    })?;
    let [anchor_a, anchor_b] = if plate_only {
        placeholder_anchors(primary)?
    } else {
        match pick_anchors_and_bounds(&inspection.snapshot, primary, &subjects, plane) {
            Ok((anchors, _)) => anchors,
            Err(_) => placeholder_anchors(primary)?,
        }
    };
    let bounds = collective_bounds(&inspection.snapshot, &requested_parts, plane);

    let landscape = request.sheet_size != Sheet::A4 || request.kind != DrawingKind::SinglePart;
    let [raw_w, raw_h] = request.sheet_size.size_mm();
    let [sheet_w, sheet_h] = if landscape {
        [raw_w.max(raw_h), raw_w.min(raw_h)]
    } else {
        [raw_w.min(raw_h), raw_w.max(raw_h)]
    };
    let inset = DEFAULT_FRAME_INSET_MM;
    // Reserve right column for Part List table when requested so the primary view never collides with it.
    let table_reserve_w = if request.include_part_list {
        (sheet_w * 0.30).clamp(90.0, 145.0)
    } else {
        0.0
    };
    let draw_area_w = (sheet_w - inset * 2.0 - table_reserve_w).max(60.0);
    let usable_w = (draw_area_w - 36.0).max(40.0);
    let usable_h = (sheet_h - inset * 2.0 - 44.0).max(40.0);
    let span_x = (bounds[2] - bounds[0]).abs().max(1.0);
    let span_y = (bounds[3] - bounds[1]).abs().max(1.0);

    let target_h = if request.include_second_view {
        usable_h * 0.40
    } else {
        usable_h * 0.62
    };
    let scale = request
        .scale_denominator
        .filter(|s| s.is_finite() && *s >= 1.0 && *s <= 10_000.0)
        .unwrap_or_else(|| choose_standard_scale([span_x, span_y], [usable_w * 0.72, target_h]));

    let mid_x = 0.5 * (bounds[0] + bounds[2]) / scale;
    let mid_y = 0.5 * (bounds[1] + bounds[3]) / scale;
    let center_x = inset + draw_area_w * 0.50;
    let center_y = if request.include_second_view {
        sheet_h - inset - usable_h * 0.28
    } else {
        inset + (sheet_h - inset * 2.0) * 0.52
    };
    let origin = [
        ((center_x - mid_x) * 10.0).round() / 10.0,
        ((center_y - mid_y) * 10.0).round() / 10.0,
    ];

    let drawing_id = DrawingId::from_uuid(fresh_id()?);
    let primary_view_id = DrawingViewId::from_uuid(fresh_id()?);
    let dim_id = DimensionId::from_uuid(fresh_id()?);
    let clean_name = sanitize_drawing_label(&request.name, "DRAWING");
    let clean_project = sanitize_drawing_label(&request.project, "BEAMCRAFT");
    let clean_author = sanitize_drawing_label(&request.author, "ENGINEER");
    let view_title = match plane {
        Plane::Front => "FRONT VIEW",
        Plane::Top => "TOP VIEW",
        Plane::Right => "SIDE VIEW",
    };

    let mut extra_views = Vec::new();
    if request.include_second_view {
        let second_plane = match plane {
            Plane::Front => Plane::Top,
            Plane::Top => Plane::Front,
            Plane::Right => Plane::Top,
        };
        let second_title = match second_plane {
            Plane::Front => "FRONT VIEW",
            Plane::Top => "TOP VIEW",
            Plane::Right => "SIDE VIEW",
        };
        let b2 = collective_bounds(&inspection.snapshot, &requested_parts, second_plane);
        let mid2_x = 0.5 * (b2[0] + b2[2]) / scale;
        let mid2_y = 0.5 * (b2[1] + b2[3]) / scale;
        let cy2 = inset + TITLE_BLOCK_HEIGHT_MM + usable_h * 0.25;
        extra_views.push(ViewSpec {
            id: DrawingViewId::from_uuid(fresh_id()?),
            plane: second_plane,
            scale_denominator: scale,
            paper_origin_mm: [
                ((center_x - mid2_x) * 10.0).round() / 10.0,
                ((cy2 - mid2_y) * 10.0).round() / 10.0,
            ],
            title: Some(second_title.to_owned()),
        });
    }

    let drawings_root = request.store.join("drawings");
    std::fs::create_dir_all(&drawings_root).map_err(|_| {
        Refusal::new(
            ErrorCode::BackendUnavailable,
            "could not create project drawings directory",
        )
    })?;
    let document_dir = drawings_root.join(drawing_folder_name(&clean_name, drawing_id));
    let context = doc_context(ExpectedBase::Initial, request.actor.as_deref())?;

    let sheet_spec = SheetSpec {
        size: request.sheet_size,
        frame: SheetFrame { inset_mm: inset },
        title: TitleBlock {
            project: clean_project,
            author: clean_author,
        },
    };

    let _revised = capture_drawing(&document_dir, &request.store, context, |pin| {
        Drawing::admit(DrawingSpec {
            id: drawing_id,
            name: clean_name.clone(),
            source: pin,
            member: primary,
            subjects: subjects.clone(),
            view: ViewSpec {
                id: primary_view_id,
                plane,
                scale_denominator: scale,
                paper_origin_mm: origin,
                title: Some(view_title.to_owned()),
            },
            views: extra_views,
            sections: Vec::new(),
            details: Vec::new(),
            dimension: DimensionSpec {
                id: dim_id,
                anchors: [anchor_a, anchor_b],
                paper_offset_mm: -8.0,
                decimal_places: 0,
            },
            drafting: Vec::new(),
            sheet: Some(sheet_spec),
            layers: Vec::new(),
        })
        .map_err(Refusal::from)
    })?;

    let default_view_settings = ViewDisplaySettings {
        show_grids: request.kind == DrawingKind::GeneralArrangement,
        grid_bubbles: GridBubbleMode::Both,
        grid_extension_mm: 10.0,
        show_hidden_lines: request.kind != DrawingKind::GeneralArrangement,
        lines: PartLinesSettings {
            visible_lines: LineAppearance {
                visible: true,
                style: LineStyle::Solid,
                color: LineColor::Black,
            },
            hidden_lines: LineAppearance {
                visible: request.kind == DrawingKind::Assembly,
                style: LineStyle::Dashed,
                color: LineColor::Gray,
            },
            own_hidden_lines: LineAppearance {
                visible: request.kind != DrawingKind::GeneralArrangement,
                style: LineStyle::Dashed,
                color: LineColor::Gray,
            },
            reference_lines: LineAppearance {
                visible: false,
                style: LineStyle::DashDot,
                color: LineColor::Magenta,
            },
            show_fillet_lines: false,
        },
        auto_marks: AutoMarkSettings {
            enabled: request.kind != DrawingKind::SinglePart,
            elements: if request.kind == DrawingKind::GeneralArrangement {
                vec![MarkElement::Position]
            } else {
                vec![MarkElement::Position, MarkElement::Profile]
            },
            frame: MarkFrame::None,
            ..AutoMarkSettings::default()
        },
        auto_dims: AutoDimSettings {
            grid_dimensions: request.kind == DrawingKind::GeneralArrangement,
            overall_dimensions: true,
            offset_mm: 10.0,
            arrow_style: DimArrowStyle::Tick,
        },
        ..ViewDisplaySettings::default()
    };

    let mut extras = DrawingExtras {
        kind: request.kind,
        assembly_name: request.assembly_name,
        extra_part_ids,
        plate_only,
        landscape,
        hide_primary_dim: true,
        default_view_settings,
        show_auto_marks: request.kind != DrawingKind::SinglePart,
        ..DrawingExtras::default()
    };
    if request.include_part_list {
        let assembly_views = assemblies(&store).unwrap_or_default();
        let mut table = DrawingTable {
            id: fresh_id()?.to_string(),
            title: "PART LIST".to_owned(),
            source: DrawingTableSource::PartList,
            scope: DrawingTableScope::DrawingElements,
            origin_mm: [inset + 4.0, sheet_h - inset - 4.0],
            headers: Vec::new(),
            col_widths_mm: Vec::new(),
            rows: Vec::new(),
            totals: None,
            row_height_mm: 5.0,
            header_height_mm: 6.0,
            text_height_mm: 2.2,
            show_title: true,
        };
        if populate_table_from_store(
            &mut table,
            &inspection,
            &assembly_views,
            None,
            &[],
            &requested_parts,
        )
        .is_ok()
        {
            let tw = table.total_width_mm();
            let x = (sheet_w - inset - tw - 2.0).max(inset + 2.0);
            table.origin_mm = [((x * 10.0).round()) / 10.0, sheet_h - inset - 2.0];
            extras.tables.push(table);
        }
    }
    extras.save(&document_dir)?;
    // Materialize automatic grid & overall dimensions as real draggable/editable ViewDimension objects.
    let (mut reply, tail) = build_canvas(&document_dir, Some(&request.store))?;
    if let Reply::DrawingCanvas(ref mut canvas) = reply {
        let mut generated = Vec::new();
        for view in &canvas.views {
            let cfg = canvas.extras.settings_for_view(view.id);
            generated.extend(generate_auto_dimensions(
                view,
                &cfg,
                cfg.auto_dims.grid_dimensions,
                cfg.auto_dims.overall_dimensions,
            ));
        }
        if !generated.is_empty() {
            canvas.extras.dimensions.extend(generated);
            canvas.extras.save(&document_dir)?;
        }
    }
    Ok((reply, tail))
}

fn bounds_of_edges(edges: &[CanvasEdge], contours: &[Vec<[f64; 2]>]) -> Option<[f64; 4]> {
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for edge in edges {
        for [x, y] in edge.paper_mm {
            low[0] = low[0].min(x);
            low[1] = low[1].min(y);
            high[0] = high[0].max(x);
            high[1] = high[1].max(y);
        }
    }
    for poly in contours {
        for [x, y] in poly {
            low[0] = low[0].min(*x);
            low[1] = low[1].min(*y);
            high[0] = high[0].max(*x);
            high[1] = high[1].max(*y);
        }
    }
    (low[0].is_finite() && high[0].is_finite()).then_some([low[0], low[1], high[0], high[1]])
}

fn all_drawing_elements(drawing: &Drawing, extras: &DrawingExtras) -> Vec<ElementId> {
    let spec = drawing.spec();
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    if !extras.plate_only && seen.insert(spec.member) {
        ids.push(spec.member);
    }
    for &id in &spec.subjects {
        if seen.insert(id) {
            ids.push(id);
        }
    }
    for &id in &extras.extra_part_ids {
        if seen.insert(id) {
            ids.push(id);
        }
    }
    for cfg in extras.view_settings.values() {
        for &id in &cfg.filter_element_ids {
            if seen.insert(id) {
                ids.push(id);
            }
        }
    }
    ids
}

fn build_canvas(directory: &Path, model_store: Option<&Path>) -> Result<(Reply, Vec<u8>), Refusal> {
    let doc_store = DocumentStore::open(directory)?;
    let (revision, freshness) = inspect_drawing(&doc_store, model_store)?;
    let head = DrawingHead::read(&revision, freshness)?;
    let versions = read_versions(&doc_store)?;
    let extras = DrawingExtras::load(directory)?;

    let inspection = revision.source.inspect()?;
    let snapshot = &inspection.snapshot;
    let drawing = &revision.drawing;
    let spec = drawing.spec();
    let all_elements = all_drawing_elements(drawing, &extras);

    // Primary associative dimension (present when primary member resolves).
    let primary_dimension = if extras.plate_only {
        None
    } else {
        match projection::resolve(drawing, snapshot) {
            Ok(proj) => match proj.dimension {
                DimensionProjection::Resolved(dim) => Some(CanvasDimension {
                    anchors_paper_mm: dim.anchors_paper_mm,
                    line_paper_mm: dim.line_paper_mm,
                    label_mm: dim.label_mm,
                }),
                DimensionProjection::Unresolved(_) => None,
            },
            Err(_) => None,
        }
    };

    let elements_for_view = |view_id: DrawingViewId| -> Vec<ElementId> {
        let cfg = extras.settings_for_view(view_id);
        if cfg.filter_element_ids.is_empty() {
            all_elements.clone()
        } else {
            cfg.filter_element_ids
        }
    };

    let project_view_edges = |view: &ViewSpec| -> Vec<CanvasEdge> {
        let ids = elements_for_view(view.id);
        let mut edges = Vec::new();
        if let Ok(classified) = projection::resolve_parts_view_classified(&ids, view, snapshot) {
            for (id, e, cat) in classified {
                let category = match cat {
                    EdgeCategory::Visible => EdgeLineKind::Visible,
                    EdgeCategory::Hidden => EdgeLineKind::Hidden,
                    EdgeCategory::OwnHidden => EdgeLineKind::OwnHidden,
                    EdgeCategory::Fillet => EdgeLineKind::Fillet,
                };
                edges.push(CanvasEdge {
                    element_id: id,
                    paper_mm: e.paper_mm,
                    hidden: category != EdgeLineKind::Visible,
                    category,
                });
            }
        }
        edges
    };

    // Project project grid lines into orthographic drawing views so GA plans and elevations
    // show structural grid axes (`1`, `2`, `А`, `Б`) with bubbles and grid-to-grid dimensions.
    let grid_views = crate::view::grid_views(inspection.grids.iter()).unwrap_or_default();

    let project_view_grids = |plane: Plane,
                              origin: [f64; 2],
                              scale: f64,
                              bounds: Option<[f64; 4]>,
                              ext_mm: f64|
     -> Vec<CanvasGridLine> {
        let mut out = Vec::new();
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let ext = ext_mm.clamp(2.0, 40.0);
        for grid in &grid_views {
            for fam in &grid.families {
                for line in &fam.lines {
                    let [[x0, y0, _], [x1, y1, _]] = line.world;
                    match plane {
                        Plane::Top => {
                            let dx = (x1 - x0).abs();
                            let dy = (y1 - y0).abs();
                            let mut a = [origin[0] + x0 / scale, origin[1] + y0 / scale];
                            let mut b = [origin[0] + x1 / scale, origin[1] + y1 / scale];
                            let axis = if dx < 1.0 && dy >= 1.0 {
                                if let Some([_, by0, _, by1]) = bounds {
                                    a[1] = by0 - ext;
                                    b[1] = by1 + ext;
                                }
                                "vertical"
                            } else if dy < 1.0 && dx >= 1.0 {
                                if let Some([bx0, _, bx1, _]) = bounds {
                                    a[0] = bx0 - ext;
                                    b[0] = bx1 + ext;
                                }
                                "horizontal"
                            } else {
                                "angled"
                            };
                            let coord = if axis == "vertical" {
                                0.5 * (x0 + x1)
                            } else {
                                0.5 * (y0 + y1)
                            };
                            out.push(CanvasGridLine {
                                label: line.label.clone(),
                                axis: axis.to_owned(),
                                a_paper_mm: a,
                                b_paper_mm: b,
                                model_coord_mm: coord,
                            });
                        }
                        Plane::Front => {
                            if (x1 - x0).abs() < 1.0 && (y1 - y0).abs() >= 1.0 {
                                let gx = origin[0] + 0.5 * (x0 + x1) / scale;
                                let (y_lo, y_hi) = match bounds {
                                    Some([_, by0, _, by1]) => (by0 - ext, by1 + ext),
                                    None => (origin[1] - ext, origin[1] + 50.0 + ext),
                                };
                                out.push(CanvasGridLine {
                                    label: line.label.clone(),
                                    axis: "vertical".to_owned(),
                                    a_paper_mm: [gx, y_lo],
                                    b_paper_mm: [gx, y_hi],
                                    model_coord_mm: 0.5 * (x0 + x1),
                                });
                            }
                        }
                        Plane::Right => {
                            if (y1 - y0).abs() < 1.0 && (x1 - x0).abs() >= 1.0 {
                                let gx = origin[0] + 0.5 * (y0 + y1) / scale;
                                let (y_lo, y_hi) = match bounds {
                                    Some([_, by0, _, by1]) => (by0 - ext, by1 + ext),
                                    None => (origin[1] - ext, origin[1] + 50.0 + ext),
                                };
                                out.push(CanvasGridLine {
                                    label: line.label.clone(),
                                    axis: "vertical".to_owned(),
                                    a_paper_mm: [gx, y_lo],
                                    b_paper_mm: [gx, y_hi],
                                    model_coord_mm: 0.5 * (y0 + y1),
                                });
                            }
                        }
                    }
                }
            }
        }
        out
    };

    let mut views = Vec::new();
    // Primary view (applies optional interactive origin/scale/plane/title overrides from extras).
    let mut primary_spec = spec.view.clone();
    if let Some(orig) = extras.primary_origin_override {
        primary_spec.paper_origin_mm = orig;
    }
    if let Some(sc) = extras
        .primary_scale_override
        .filter(|s| s.is_finite() && *s >= 1.0 && *s <= 10_000.0)
    {
        primary_spec.scale_denominator = sc;
    }
    if let Some(pl) = extras
        .primary_plane_override
        .as_deref()
        .and_then(Plane::parse)
    {
        primary_spec.plane = pl;
    }
    if let Some(title) = &extras.primary_title_override {
        primary_spec.title = Some(title.clone());
    }
    let primary_edges = project_view_edges(&primary_spec);
    let primary_bounds = bounds_of_edges(&primary_edges, &[]);
    let primary_cfg = extras.settings_for_view(primary_spec.id);
    let primary_grids = project_view_grids(
        primary_spec.plane,
        primary_spec.paper_origin_mm,
        primary_spec.scale_denominator,
        primary_bounds,
        primary_cfg.grid_extension_mm,
    );
    views.push(CanvasView {
        id: primary_spec.id,
        kind: CanvasViewKind::Primary,
        plane: Some(primary_spec.plane.as_str().to_owned()),
        cut_mm: None,
        cut_side: None,
        parent_id: None,
        detail_center_mm: None,
        detail_radius_mm: None,
        scale_denominator: primary_spec.scale_denominator,
        origin: primary_spec.paper_origin_mm,
        title: primary_spec.title.clone(),
        edges: primary_edges,
        grid_lines: primary_grids,
        cut_contours: Vec::new(),
        detail_ring: None,
        bounds_mm: primary_bounds,
    });

    // Additional placed views.
    for view in drawing.views() {
        let edges = project_view_edges(view);
        let bounds = bounds_of_edges(&edges, &[]);
        let cfg = extras.settings_for_view(view.id);
        let grid_lines = project_view_grids(
            view.plane,
            view.paper_origin_mm,
            view.scale_denominator,
            bounds,
            cfg.grid_extension_mm,
        );
        views.push(CanvasView {
            id: view.id,
            kind: CanvasViewKind::Placed,
            plane: Some(view.plane.as_str().to_owned()),
            cut_mm: None,
            cut_side: None,
            parent_id: None,
            detail_center_mm: None,
            detail_radius_mm: None,
            scale_denominator: view.scale_denominator,
            origin: view.paper_origin_mm,
            title: view.title.clone(),
            edges,
            grid_lines,
            cut_contours: Vec::new(),
            detail_ring: None,
            bounds_mm: bounds,
        });
    }

    // Section views (supports both members and plates, respecting per-view filters & depth slab).
    for section in drawing.sections() {
        let mut edges = Vec::new();
        let mut cut_contours = Vec::new();
        let cfg = extras.settings_for_view(section.id);
        let sec_elements = elements_for_view(section.id);
        for id in sec_elements {
            if let Ok((part_edges, contour)) = projection::resolve_part_section_with_depth(
                id,
                section,
                cfg.section_depth_forward_mm,
                cfg.section_depth_behind_mm,
                snapshot,
            ) {
                for e in part_edges {
                    edges.push(CanvasEdge {
                        element_id: id,
                        paper_mm: e.paper_mm,
                        hidden: false,
                        category: EdgeLineKind::Visible,
                    });
                }
                if contour.len() >= 3 {
                    cut_contours.push(contour);
                }
            }
        }
        let bounds = bounds_of_edges(&edges, &cut_contours);
        let grid_lines = project_view_grids(
            section.plane,
            section.paper_origin_mm,
            section.scale_denominator,
            bounds,
            cfg.grid_extension_mm,
        );
        views.push(CanvasView {
            id: section.id,
            kind: CanvasViewKind::Section,
            plane: Some(section.plane.as_str().to_owned()),
            cut_mm: Some(section.cut_mm),
            cut_side: Some(section.side.as_str().to_owned()),
            parent_id: None,
            detail_center_mm: None,
            detail_radius_mm: None,
            scale_denominator: section.scale_denominator,
            origin: section.paper_origin_mm,
            title: section.title.clone(),
            edges,
            grid_lines,
            cut_contours,
            detail_ring: None,
            bounds_mm: bounds,
        });
    }

    // Detail views (supports both members and plates!).
    for detail in drawing.details() {
        let parent_view = if detail.parent == primary_spec.id {
            Some(&primary_spec)
        } else {
            drawing.views().iter().find(|v| v.id == detail.parent)
        };
        let mut edges = Vec::new();
        let mut ring = None;
        if let Some(parent) = parent_view {
            let ratio = parent.scale_denominator / detail.scale_denominator;
            ring = Some((detail.paper_origin_mm, detail.radius_mm * ratio));
            let det_cfg = extras.settings_for_view(detail.id);
            let det_elements = if det_cfg.filter_element_ids.is_empty() {
                elements_for_view(detail.parent)
            } else {
                det_cfg.filter_element_ids
            };
            for id in det_elements {
                if let Ok(part_edges) =
                    projection::resolve_part_detail(id, parent, detail, snapshot)
                {
                    for e in part_edges {
                        edges.push(CanvasEdge {
                            element_id: id,
                            paper_mm: e.paper_mm,
                            hidden: false,
                            category: EdgeLineKind::Visible,
                        });
                    }
                }
            }
        }
        let bounds = ring
            .map(|([cx, cy], r)| [cx - r, cy - r, cx + r, cy + r])
            .or_else(|| bounds_of_edges(&edges, &[]));
        views.push(CanvasView {
            id: detail.id,
            kind: CanvasViewKind::Detail,
            plane: None,
            cut_mm: None,
            cut_side: None,
            parent_id: Some(detail.parent),
            detail_center_mm: Some(detail.center_paper_mm),
            detail_radius_mm: Some(detail.radius_mm),
            scale_denominator: detail.scale_denominator,
            origin: detail.paper_origin_mm,
            title: detail.title.clone(),
            edges,
            grid_lines: Vec::new(),
            cut_contours: Vec::new(),
            detail_ring: ring,
            bounds_mm: bounds,
        });
    }

    // Part metadata for smart part marks.
    let bom_rows = bom::rows(&inspection, &inspection.marks).unwrap_or_default();
    let marks_by_id: BTreeMap<ElementId, String> = inspection
        .marks
        .iter()
        .map(|m| (m.id, m.mark.text(GroupKind::Part(PartKind::Beam))))
        .collect();
    let drawn_set: BTreeSet<ElementId> = all_elements.iter().copied().collect();
    let parts: Vec<CanvasPartInfo> = bom_rows
        .into_iter()
        .filter(|r| drawn_set.contains(&r.id))
        .map(|r| CanvasPartInfo {
            id: r.id,
            mark: marks_by_id.get(&r.id).cloned(),
            name: r.name,
            profile: r.profile,
            material: r.material,
            length_mm: r.length_mm,
            mass_kg: r.mass_kg,
        })
        .collect();

    let layers = drawing
        .layers()
        .iter()
        .map(|l| CanvasLayer {
            id: l.id,
            name: l.name.clone(),
            visible: l.visible,
        })
        .collect();
    let drafting = drawing
        .drafting()
        .iter()
        .map(|e| CanvasDrafting {
            id: e.id,
            kind: e.geometry.kind().to_owned(),
            layer: e.layer,
            line_type: e.line_type.as_str().to_owned(),
            coordinates: e.geometry.clone().coordinates(),
            payload: e.geometry.string_payload().map(|(_, v)| v.to_owned()),
        })
        .collect();

    Ok((
        Reply::DrawingCanvas(Box::new(DrawingCanvas {
            directory: directory.to_path_buf(),
            head,
            primary_dimension,
            views,
            parts,
            layers,
            drafting,
            extras,
            versions,
        })),
        Vec::new(),
    ))
}

pub(super) fn open_drawing(
    directory: &Path,
    model_store: Option<&Path>,
) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    build_canvas(directory, model_store)
}

pub(super) fn refresh_drawing(request: RefreshDrawingRequest) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let doc_store = DocumentStore::open(&request.directory)?;
    let current = doc_store.head()?;
    let existing = current.drawing.clone();
    let context = doc_context(
        ExpectedBase::Revision(session::pipeline::host_uuid(&request.expected.to_string())?),
        request.actor.as_deref(),
    )?;
    let revised = capture_drawing(&request.directory, &request.model_store, context, |pin| {
        Ok(existing.refreshed(pin))
    })?;

    // Refresh any live tables in `drawing-extras.json` against the new model revision.
    let mut extras = DrawingExtras::load(&request.directory).unwrap_or_default();
    if !extras.tables.is_empty() {
        let model_store = crate::view::open_store(&request.model_store)?;
        let inspection = inspect_model(&model_store)?;
        let assembly_views = assemblies(&model_store).unwrap_or_default();
        let attr_model = schedules::pinned(&model_store).ok().map(|(m, _)| m);
        let stored_schedules = schedules::stored(&model_store).unwrap_or_default();
        let drawing_elements = all_drawing_elements(&revised.drawing, &extras);
        for table in &mut extras.tables {
            let _ = populate_table_from_store(
                table,
                &inspection,
                &assembly_views,
                attr_model.as_ref(),
                &stored_schedules,
                &drawing_elements,
            );
        }
        extras.save(&request.directory)?;
    }

    build_canvas(&request.directory, Some(&request.model_store))
}

pub(super) fn save_views(request: SaveDrawingViews) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let doc_store = DocumentStore::open(&request.directory)?;
    let context = doc_context(
        ExpectedBase::Revision(session::pipeline::host_uuid(&request.expected.to_string())?),
        request.actor.as_deref(),
    )?;

    let any_centered = request.views.iter().any(|v| v.center_at_origin)
        || request.sections.iter().any(|s| s.center_at_origin);
    let head_rev = if any_centered {
        Some(doc_store.head()?)
    } else {
        None
    };
    let inspect_for_center = match &head_rev {
        Some(rev) => Some(rev.source.inspect()?),
        None => None,
    };
    let effective_extras = match &request.extras {
        Some(e) => e.clone(),
        None => DrawingExtras::load(&request.directory)?,
    };
    let base_elements: Vec<ElementId> = match &head_rev {
        Some(rev) => all_drawing_elements(&rev.drawing, &effective_extras),
        None => Vec::new(),
    };

    let mut views = Vec::with_capacity(request.views.len());
    for v in request.views {
        let id = match v.id {
            Some(id) => id,
            None => DrawingViewId::from_uuid(fresh_id()?),
        };
        let plane = Plane::parse(&v.plane).ok_or_else(|| {
            Refusal::new(
                ErrorCode::InvalidArgument,
                "plane must be front, top or right",
            )
        })?;
        let title = v.title.map(|t| sanitize_drawing_label(&t, "VIEW"));
        let mut paper_origin_mm = v.origin;
        if v.center_at_origin
            && let Some(insp) = &inspect_for_center
        {
            let cfg = effective_extras.settings_for_view(id);
            let elems = if cfg.filter_element_ids.is_empty() {
                &base_elements
            } else {
                &cfg.filter_element_ids
            };
            let probe = ViewSpec {
                id,
                plane,
                scale_denominator: v.scale_denominator,
                paper_origin_mm: [0.0, 0.0],
                title: None,
            };
            let mut edges = Vec::new();
            for &el in elems {
                if let Ok(es) = projection::resolve_part_view(el, &probe, &insp.snapshot) {
                    for e in es {
                        edges.push(CanvasEdge {
                            element_id: el,
                            paper_mm: e.paper_mm,
                            hidden: false,
                            category: EdgeLineKind::Visible,
                        });
                    }
                }
            }
            if let Some([lx, ly, hx, hy]) = bounds_of_edges(&edges, &[]) {
                paper_origin_mm = [
                    ((v.origin[0] - 0.5 * (lx + hx)) * 10.0).round() / 10.0,
                    ((v.origin[1] - 0.5 * (ly + hy)) * 10.0).round() / 10.0,
                ];
            }
        }
        views.push(ViewSpec {
            id,
            plane,
            scale_denominator: v.scale_denominator,
            paper_origin_mm,
            title,
        });
    }

    let mut sections = Vec::with_capacity(request.sections.len());
    for s in request.sections {
        let id = match s.id {
            Some(id) => id,
            None => DrawingViewId::from_uuid(fresh_id()?),
        };
        let plane = Plane::parse(&s.plane).ok_or_else(|| {
            Refusal::new(
                ErrorCode::InvalidArgument,
                "plane must be front, top or right",
            )
        })?;
        let side = CutSide::parse(&s.side).ok_or_else(|| {
            Refusal::new(
                ErrorCode::InvalidArgument,
                "side must be positive or negative",
            )
        })?;
        let title = s.title.map(|t| sanitize_drawing_label(&t, "SECTION"));
        let mut paper_origin_mm = s.origin;
        if s.center_at_origin
            && let Some(insp) = &inspect_for_center
        {
            let cfg = effective_extras.settings_for_view(id);
            let elems = if cfg.filter_element_ids.is_empty() {
                &base_elements
            } else {
                &cfg.filter_element_ids
            };
            let probe = SectionSpec {
                id,
                plane,
                cut_mm: s.cut_mm,
                side,
                scale_denominator: s.scale_denominator,
                paper_origin_mm: [0.0, 0.0],
                title: None,
            };
            let mut edges = Vec::new();
            let mut contours = Vec::new();
            for &el in elems {
                if let Ok((es, contour)) = projection::resolve_part_section_with_depth(
                    el,
                    &probe,
                    cfg.section_depth_forward_mm,
                    cfg.section_depth_behind_mm,
                    &insp.snapshot,
                ) {
                    for e in es {
                        edges.push(CanvasEdge {
                            element_id: el,
                            paper_mm: e.paper_mm,
                            hidden: false,
                            category: EdgeLineKind::Visible,
                        });
                    }
                    if contour.len() >= 3 {
                        contours.push(contour);
                    }
                }
            }
            if let Some([lx, ly, hx, hy]) = bounds_of_edges(&edges, &contours) {
                paper_origin_mm = [
                    ((s.origin[0] - 0.5 * (lx + hx)) * 10.0).round() / 10.0,
                    ((s.origin[1] - 0.5 * (ly + hy)) * 10.0).round() / 10.0,
                ];
            }
        }
        sections.push(SectionSpec {
            id,
            plane,
            cut_mm: s.cut_mm,
            side,
            scale_denominator: s.scale_denominator,
            paper_origin_mm,
            title,
        });
    }

    let mut details = Vec::with_capacity(request.details.len());
    for d in request.details {
        let id = match d.id {
            Some(id) => id,
            None => DrawingViewId::from_uuid(fresh_id()?),
        };
        let title = d.title.map(|t| sanitize_drawing_label(&t, "DETAIL"));
        details.push(DetailSpec {
            id,
            parent: d.parent,
            center_paper_mm: d.center_paper_mm,
            radius_mm: d.radius_mm,
            scale_denominator: d.scale_denominator,
            paper_origin_mm: d.origin,
            title,
        });
    }

    let _revised = edit_drawing(
        &doc_store,
        context,
        DocumentEdit::Views(views, sections, details),
    )?;
    if let Some(extras) = request.extras {
        extras.save(&request.directory)?;
    }
    build_canvas(&request.directory, request.model_store.as_deref())
}

pub(super) fn save_drafting(request: SaveDrawingDrafting) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let doc_store = DocumentStore::open(&request.directory)?;
    let context = doc_context(
        ExpectedBase::Revision(session::pipeline::host_uuid(&request.expected.to_string())?),
        request.actor.as_deref(),
    )?;
    let layers: Vec<LayerSpec> = request
        .layers
        .into_iter()
        .map(|l| LayerSpec {
            id: l.id,
            name: sanitize_drawing_label(&l.name, "LAYER"),
            visible: l.visible,
        })
        .collect();
    let mut entities = Vec::with_capacity(request.drafting.len());
    for item in request.drafting {
        let line_type = LineType::parse(&item.line_type).ok_or_else(|| {
            Refusal::new(ErrorCode::InvalidArgument, "invalid drafting line type")
        })?;
        let payload = item.payload.map(|p| {
            if item.kind == "text" {
                sanitize_drawing_label(&p, "TEXT")
            } else {
                p
            }
        });
        let geometry =
            DraftingGeometry::from_parts(&item.kind, &item.coordinates, payload.as_deref())
                .ok_or_else(|| {
                    Refusal::new(ErrorCode::InvalidArgument, "invalid drafting geometry")
                })?;
        entities.push(DraftingSpec {
            id: item.id,
            geometry,
            layer: item.layer,
            line_type,
        });
    }
    let _revised = edit_drawing(
        &doc_store,
        context,
        DocumentEdit::Drafting(layers, entities),
    )?;
    build_canvas(&request.directory, request.model_store.as_deref())
}

pub(super) fn save_extras(mut request: SaveDrawingExtras) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    if request.refresh_tables && !request.extras.tables.is_empty() {
        let doc_store = DocumentStore::open(&request.directory)?;
        let head = doc_store.head()?;
        let drawing_elements = all_drawing_elements(&head.drawing, &request.extras);
        if let Some(model_path) = &request.model_store {
            let store = crate::view::open_store(model_path)?;
            let inspection = inspect_model(&store)?;
            let assembly_views = assemblies(&store).unwrap_or_default();
            let attr_model = schedules::pinned(&store).ok().map(|(m, _)| m);
            let stored_schedules = schedules::stored(&store).unwrap_or_default();
            for table in &mut request.extras.tables {
                populate_table_from_store(
                    table,
                    &inspection,
                    &assembly_views,
                    attr_model.as_ref(),
                    &stored_schedules,
                    &drawing_elements,
                )?;
            }
        } else {
            let inspection = head.source.inspect()?;
            for table in &mut request.extras.tables {
                let _ = populate_table_from_store(
                    table,
                    &inspection,
                    &[],
                    None,
                    &[],
                    &drawing_elements,
                );
            }
        }
    }
    request.extras.save(&request.directory)?;
    build_canvas(&request.directory, request.model_store.as_deref())
}

pub(super) fn export_sheet(request: DrawingSheetExport) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let doc_store = DocumentStore::open(&request.directory)?;
    let extras_preview = DrawingExtras::load(&request.directory)?;

    let (revision, version_label) = if extras_preview.plate_only {
        // Plate-only drawings carry a placeholder member id for the frozen D01 codec,
        // so export directly from the current document head using the interactive renderer.
        let head = doc_store.head()?;
        let label = head.info.revision().as_str().to_owned();
        (head, label)
    } else {
        let version = if request.publish_first {
            let version_id = DocumentVersionId::from_uuid(fresh_id()?);
            let context = doc_context(
                ExpectedBase::Revision(session::pipeline::host_uuid(
                    &request.expected.to_string(),
                )?),
                request.actor.as_deref(),
            )?;
            let published = edit_drawing(&doc_store, context, DocumentEdit::Publish(version_id))?;
            published.version.unwrap_or(version_id)
        } else {
            let head = doc_store.head()?;
            match head.latest_published {
                Some(v) => v,
                None => {
                    let version_id = DocumentVersionId::from_uuid(fresh_id()?);
                    let context = doc_context(
                        ExpectedBase::Revision(session::pipeline::host_uuid(
                            &request.expected.to_string(),
                        )?),
                        request.actor.as_deref(),
                    )?;
                    let published =
                        edit_drawing(&doc_store, context, DocumentEdit::Publish(version_id))?;
                    published.version.unwrap_or(version_id)
                }
            }
        };
        let rev = doc_store.head()?;
        (rev, version.to_string())
    };
    let drawing = &revision.drawing;
    let spec = drawing.spec();
    let sheet_spec = drawing.sheet().cloned().unwrap_or(SheetSpec {
        size: Sheet::A3,
        frame: SheetFrame {
            inset_mm: DEFAULT_FRAME_INSET_MM,
        },
        title: TitleBlock {
            project: "BEAMCRAFT".to_owned(),
            author: "ENGINEER".to_owned(),
        },
    });

    // Resolve the exact same interactive canvas geometry (members + plates + sections +
    // details + marks + drafting + tables) so SVG/PDF output matches the 2D canvas 1:1.
    let (Reply::DrawingCanvas(canvas), _) = build_canvas(&request.directory, None)? else {
        return Err(Refusal::new(
            ErrorCode::IntegrityError,
            "could not build drawing canvas for export",
        ));
    };

    let mut overlays = Vec::new();
    let mut grid_strokes = Vec::new();
    let mut grid_bubble_strokes = Vec::new();
    let mut grid_texts = Vec::new();
    let mut body_strokes = Vec::new();
    let mut hidden_strokes = Vec::new();
    let mut own_hidden_strokes = Vec::new();
    let mut fillet_strokes = Vec::new();
    let mut ref_strokes = Vec::new();
    let mut view_titles = Vec::new();
    let mut auto_mark_strokes = Vec::new();
    let mut auto_mark_texts = Vec::new();

    for view in &canvas.views {
        let cfg = canvas.extras.settings_for_view(view.id);
        let exact = cfg.representation == PartRepresentation::Exact;
        for edge in &view.edges {
            match edge.category {
                EdgeLineKind::Visible => {
                    if cfg.lines.visible_lines.visible {
                        body_strokes.push(edge.paper_mm);
                    }
                }
                EdgeLineKind::Hidden => {
                    if exact && cfg.lines.hidden_lines.visible {
                        hidden_strokes.push(edge.paper_mm);
                    }
                }
                EdgeLineKind::OwnHidden => {
                    if exact && cfg.lines.own_hidden_lines.visible {
                        own_hidden_strokes.push(edge.paper_mm);
                    }
                }
                EdgeLineKind::Fillet => {
                    if exact && cfg.lines.show_fillet_lines {
                        fillet_strokes.push(edge.paper_mm);
                    }
                }
            }
        }
        if cfg.lines.reference_lines.visible || cfg.show_center_lines {
            for part in &canvas.parts {
                let mut lo = [f64::INFINITY; 2];
                let mut hi = [f64::NEG_INFINITY; 2];
                for edge in &view.edges {
                    if edge.element_id == part.id && edge.category != EdgeLineKind::Fillet {
                        for p in edge.paper_mm {
                            lo[0] = lo[0].min(p[0]);
                            lo[1] = lo[1].min(p[1]);
                            hi[0] = hi[0].max(p[0]);
                            hi[1] = hi[1].max(p[1]);
                        }
                    }
                }
                if lo[0].is_finite() {
                    let mx = 0.5 * (lo[0] + hi[0]);
                    let my = 0.5 * (lo[1] + hi[1]);
                    if (hi[0] - lo[0]) >= (hi[1] - lo[1]) {
                        ref_strokes.push([[lo[0] - 1.5, my], [hi[0] + 1.5, my]]);
                    } else {
                        ref_strokes.push([[mx, lo[1] - 1.5], [mx, hi[1] + 1.5]]);
                    }
                }
            }
        }
        for contour in &view.cut_contours {
            for (a, b) in contour.iter().zip(contour.iter().skip(1)) {
                body_strokes.push([*a, *b]);
            }
            if let [first, .., last] = contour.as_slice() {
                body_strokes.push([*last, *first]);
            }
        }
        if let Some((center, radius)) = view.detail_ring {
            push_circle_strokes(&mut body_strokes, center, radius, 48);
        }

        // Projected grid lines + circular bubbles.
        if cfg.show_grids {
            let bubble_r = 3.5;
            for g in &view.grid_lines {
                grid_strokes.push([g.a_paper_mm, g.b_paper_mm]);
                let dx = g.b_paper_mm[0] - g.a_paper_mm[0];
                let dy = g.b_paper_mm[1] - g.a_paper_mm[1];
                let len = dx.hypot(dy);
                if len > 0.5 {
                    let ux = dx / len;
                    let uy = dy / len;
                    let draw_bubble =
                        |end: [f64; 2],
                         sign: f64,
                         strokes: &mut Vec<[[f64; 2]; 2]>,
                         texts: &mut Vec<SheetOverlayText>| {
                            let c = [end[0] + sign * ux * bubble_r, end[1] + sign * uy * bubble_r];
                            push_circle_strokes(strokes, c, bubble_r, 20);
                            let lbl = sanitize_overlay_text(&g.label);
                            if !lbl.is_empty() {
                                texts.push(SheetOverlayText {
                                    text: lbl.clone(),
                                    origin_mm: [
                                        c[0] - lbl.chars().count() as f64 * 0.9,
                                        c[1] - 1.3,
                                    ],
                                    height_mm: 2.8,
                                });
                            }
                        };
                    match cfg.grid_bubbles {
                        GridBubbleMode::Both => {
                            draw_bubble(
                                g.a_paper_mm,
                                -1.0,
                                &mut grid_bubble_strokes,
                                &mut grid_texts,
                            );
                            draw_bubble(
                                g.b_paper_mm,
                                1.0,
                                &mut grid_bubble_strokes,
                                &mut grid_texts,
                            );
                        }
                        GridBubbleMode::Start => {
                            draw_bubble(
                                g.a_paper_mm,
                                -1.0,
                                &mut grid_bubble_strokes,
                                &mut grid_texts,
                            );
                        }
                        GridBubbleMode::End => {
                            draw_bubble(
                                g.b_paper_mm,
                                1.0,
                                &mut grid_bubble_strokes,
                                &mut grid_texts,
                            );
                        }
                        GridBubbleMode::None => {}
                    }
                }
            }
        }

        if cfg.label.position != ViewLabelPosition::Hidden {
            let title_text = cfg
                .label
                .format_title(view.title.as_deref(), view.scale_denominator);
            if !title_text.is_empty() {
                let text_h = cfg.label.text_height_mm.clamp(2.0, 8.0);
                let mut base_pad = if cfg.show_grids {
                    cfg.grid_extension_mm + 9.0
                } else {
                    7.5
                };
                if cfg.auto_dims.overall_dimensions || cfg.auto_dims.grid_dimensions {
                    let bubble_pad = if cfg.show_grids && cfg.grid_bubbles != GridBubbleMode::None {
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
                    if cfg.label.position == ViewLabelPosition::Bottom
                        && cfg.auto_dims.overall_dimensions
                    {
                        base_pad = base_pad.max(dim_off + 6.5);
                    } else if cfg.label.position == ViewLabelPosition::Top
                        && cfg.auto_dims.grid_dimensions
                    {
                        base_pad = base_pad.max(dim_off + 5.5);
                    }
                }
                let pad = base_pad + cfg.label.offset_mm;
                let est_w = title_text.chars().count() as f64 * text_h * 0.62;
                let title_pos = match view.bounds_mm {
                    Some([lx, ly, hx, hy]) => {
                        let x = match cfg.label.align {
                            ViewLabelAlign::Left => lx,
                            ViewLabelAlign::Center => 0.5 * (lx + hx) - est_w * 0.5,
                            ViewLabelAlign::Right => hx - est_w,
                        };
                        let y = match cfg.label.position {
                            ViewLabelPosition::Top => hy + pad,
                            ViewLabelPosition::Bottom | ViewLabelPosition::Hidden => ly - pad,
                        };
                        [x, y]
                    }
                    None => [
                        view.origin[0],
                        match cfg.label.position {
                            ViewLabelPosition::Top => view.origin[1] + pad,
                            _ => view.origin[1] - pad,
                        },
                    ],
                };
                view_titles.push(SheetOverlayText {
                    text: title_text,
                    origin_mm: title_pos,
                    height_mm: text_h,
                });
            }
        }
        if canvas.extras.show_auto_marks && cfg.auto_marks.enabled {
            let mh = cfg.auto_marks.text_height_mm.clamp(1.8, 8.0);
            for part in &canvas.parts {
                let label = format_part_mark_elements(part, &cfg.auto_marks.elements);
                if label.is_empty() {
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
                if lo[0].is_finite() {
                    let tx = lo[0];
                    let ty = hi[1] + 2.0;
                    if cfg.auto_marks.frame == MarkFrame::Box {
                        let w = label.chars().count() as f64 * mh * 0.72 + 2.0;
                        auto_mark_strokes.push([[tx - 1.0, ty - 0.8], [tx + w, ty - 0.8]]);
                        auto_mark_strokes.push([[tx + w, ty - 0.8], [tx + w, ty + mh + 0.8]]);
                        auto_mark_strokes
                            .push([[tx + w, ty + mh + 0.8], [tx - 1.0, ty + mh + 0.8]]);
                        auto_mark_strokes.push([[tx - 1.0, ty + mh + 0.8], [tx - 1.0, ty - 0.8]]);
                    }
                    auto_mark_texts.push(SheetOverlayText {
                        text: label,
                        origin_mm: [tx, ty],
                        height_mm: mh,
                    });
                }
            }
        }
    }
    if !grid_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "gridline",
            dash: Some(&[6.0, 2.0, 1.0, 2.0]),
            strokes: grid_strokes,
            texts: Vec::new(),
        });
    }
    if !grid_bubble_strokes.is_empty() || !grid_texts.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "gridbubble",
            dash: None,
            strokes: grid_bubble_strokes,
            texts: grid_texts,
        });
    }
    let def_lines = &canvas.extras.default_view_settings.lines;
    if !fillet_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "fillet",
            dash: None,
            strokes: fillet_strokes,
            texts: Vec::new(),
        });
    }
    if !hidden_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "hidden",
            dash: def_lines.hidden_lines.style.dash_mm(),
            strokes: hidden_strokes,
            texts: Vec::new(),
        });
    }
    if !own_hidden_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "ownhidden",
            dash: def_lines.own_hidden_lines.style.dash_mm(),
            strokes: own_hidden_strokes,
            texts: Vec::new(),
        });
    }
    if !ref_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "referenceline",
            dash: def_lines.reference_lines.style.dash_mm(),
            strokes: ref_strokes,
            texts: Vec::new(),
        });
    }
    if !body_strokes.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "body",
            dash: def_lines.visible_lines.style.dash_mm(),
            strokes: body_strokes,
            texts: Vec::new(),
        });
    }
    if !view_titles.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "viewtitle",
            dash: None,
            strokes: Vec::new(),
            texts: view_titles,
        });
    }
    if !auto_mark_strokes.is_empty() || !auto_mark_texts.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "membermark",
            dash: None,
            strokes: auto_mark_strokes,
            texts: auto_mark_texts,
        });
    }
    if !canvas.extras.hide_primary_dim
        && let Some(dim) = &canvas.primary_dimension
    {
        let mid = [
            0.5 * (dim.line_paper_mm[0][0] + dim.line_paper_mm[1][0]),
            0.5 * (dim.line_paper_mm[0][1] + dim.line_paper_mm[1][1]),
        ];
        overlays.push(SheetOverlayLayer {
            class: "dimension",
            dash: None,
            strokes: vec![
                [dim.anchors_paper_mm[0], dim.line_paper_mm[0]],
                [dim.anchors_paper_mm[1], dim.line_paper_mm[1]],
                dim.line_paper_mm,
            ],
            texts: vec![SheetOverlayText {
                text: dim.label_mm.clone(),
                origin_mm: [mid[0] - dim.label_mm.len() as f64 * 0.9, mid[1] + 1.5],
                height_mm: 2.8,
            }],
        });
    }
    // Visible drafting entities.
    let mut draft_strokes = Vec::new();
    let mut draft_texts = Vec::new();
    for entity in &canvas.drafting {
        let visible = canvas
            .layers
            .iter()
            .find(|l| l.id == entity.layer)
            .is_none_or(|l| l.visible);
        if !visible {
            continue;
        }
        let c = &entity.coordinates;
        match entity.kind.as_str() {
            "line" => {
                if let [ax, ay, bx, by] = c.as_slice() {
                    draft_strokes.push([[*ax, *ay], [*bx, *by]]);
                }
            }
            "rectangle" => {
                if let [ax, ay, bx, by] = c.as_slice() {
                    draft_strokes.push([[*ax, *ay], [*bx, *ay]]);
                    draft_strokes.push([[*bx, *ay], [*bx, *by]]);
                    draft_strokes.push([[*bx, *by], [*ax, *by]]);
                    draft_strokes.push([[*ax, *by], [*ax, *ay]]);
                }
            }
            "circle" => {
                if let [cx, cy, r] = c.as_slice() {
                    let steps = 36usize;
                    for i in 0..steps {
                        let a0 = (i as f64) * std::f64::consts::TAU / (steps as f64);
                        let a1 = ((i + 1) as f64) * std::f64::consts::TAU / (steps as f64);
                        draft_strokes.push([
                            [*cx + *r * a0.cos(), *cy + *r * a0.sin()],
                            [*cx + *r * a1.cos(), *cy + *r * a1.sin()],
                        ]);
                    }
                }
            }
            "text" => {
                if let ([ax, ay, h, ..], Some(txt)) = (c.as_slice(), &entity.payload) {
                    draft_texts.push(SheetOverlayText {
                        text: txt.clone(),
                        origin_mm: [*ax, *ay],
                        height_mm: *h,
                    });
                }
            }
            _ => {}
        }
    }
    if !draft_strokes.is_empty() || !draft_texts.is_empty() {
        overlays.push(SheetOverlayLayer {
            class: "drafting",
            dash: None,
            strokes: draft_strokes,
            texts: draft_texts,
        });
    }

    let mut view_frames: BTreeMap<DrawingViewId, ([f64; 2], f64)> = BTreeMap::new();
    for v in &canvas.views {
        view_frames.insert(v.id, (v.origin, v.scale_denominator));
    }
    let sheet_size_mm = canvas.extras.sheet_dimensions_mm(sheet_spec.size);
    overlays.extend(canvas.extras.to_overlay_layers(
        &view_frames,
        sheet_size_mm,
        sheet_spec.frame.inset_mm,
    ));

    let metadata = format!(
        "beamcraft-drawing-sheet/1 drawing={} version={} sheet={} source_revision={}",
        spec.id,
        version_label,
        sheet_spec.size.as_str(),
        spec.source.revision
    );
    let primary_scale = canvas
        .views
        .first()
        .map_or(spec.view.scale_denominator, |v| v.scale_denominator);
    let bytes = export_interactive_sheet(
        &sheet_spec,
        canvas.extras.landscape,
        &spec.name,
        primary_scale,
        &metadata,
        &overlays,
        request.format == Format::Pdf,
        DrawingFont::default(),
    )?;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&request.destination)
        .map_err(|_| {
            Refusal::new(
                ErrorCode::InvalidArgument,
                "drawing export destination cannot be written",
            )
        })?;
    if file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        return Err(Refusal::new(
            ErrorCode::BackendUnavailable,
            "drawing export could not be written",
        ));
    }
    Ok((Reply::DrawingExported(bytes.len()), Vec::new()))
}

pub(super) fn delete_drawing(
    store_path: &Path,
    directory: &Path,
) -> Result<(Reply, Vec<u8>), Refusal> {
    let drawings_root = store_path.join("drawings");
    let canonical_root = std::fs::canonicalize(&drawings_root)
        .map_err(|_| Refusal::new(ErrorCode::NotFound, "project drawings folder was not found"))?;
    let canonical_dir = std::fs::canonicalize(directory)
        .map_err(|_| Refusal::new(ErrorCode::NotFound, "drawing directory was not found"))?;
    if !canonical_dir.starts_with(&canonical_root) || canonical_dir == canonical_root {
        return Err(Refusal::new(
            ErrorCode::InvalidArgument,
            "only drawings inside the open project's drawings folder can be deleted",
        ));
    }
    std::fs::remove_dir_all(&canonical_dir).map_err(|_| {
        Refusal::new(
            ErrorCode::BackendUnavailable,
            "drawing directory could not be removed",
        )
    })?;
    Ok((Reply::DrawingDeleted, Vec::new()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::drawing::extras::{DimOrientation, DrawingMark, MarkFrame, ViewDimension};
    use crate::numbering::numbering_preview;
    use crate::numbering_approval::approve_numbering;
    use crate::part_creation::{Member, NewPart, Profile, Shape, StraightKind, create};
    use crate::worker::tables::{TablePreset, TableQuery};
    use beamcraft_engine::numbering::Settings;
    use beamcraft_engine::numbering_approval::ApproveNumbering;
    use beamcraft_host::revision::NoFault;

    #[test]
    fn full_numbering_drawing_section_dimension_mark_table_and_export_round_trip() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_dir =
            std::env::temp_dir().join(format!("bc-draw-846-847-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&store_dir).unwrap();

        // 1. Define a rectangle profile and create a straight beam member.
        let (Reply::DefinedProfile(profile_digest), _) =
            super::super::definition::commit(super::super::definition::NewProfile {
                store: store_dir.clone(),
                actor: None,
                geometry: crate::definition::ProfileGeometry::Rectangle {
                    width_mm: 150.0,
                    height_mm: 300.0,
                },
                designation: Some("150X300".into()),
            })
            .unwrap()
        else {
            panic!("expected DefinedProfile");
        };
        let created = create(&NewPart {
            store: store_dir.clone(),
            actor: None,
            name: Some("MAIN BEAM".into()),
            class: 1,
            material: None,
            plane: None,
            shape: Shape::Member(Member {
                kind: StraightKind::Beam,
                start: "0,0,0".into(),
                end: "3000,0,0".into(),
                axis_lock: "none".into(),
                profile: Profile::Pinned(profile_digest.to_string()),
                roll_rad: None,
                orientation_xyzw: None,
                position: None,
            }),
        })
        .unwrap();

        // 2. Run numbering preview and approve (#846).
        let store = crate::view::open_store(&store_dir).unwrap();
        let settings = Settings::default();
        let preview = numbering_preview(&store, &settings, None).unwrap();
        let ctx = super::super::element::mutation_context(None).unwrap();
        approve_numbering(
            &store,
            &ctx,
            &ApproveNumbering {
                settings,
                preview_token: preview.preview.token,
            },
            &mut NoFault,
        )
        .unwrap();

        // Verify stored mark appears on part_view & ViewGuides.
        let inspection = inspect_model(&store).unwrap();
        let part = crate::part_view::read(&inspection, created.id).unwrap();
        assert_eq!(part.mark.as_deref(), Some("B1"));
        let guides = crate::view::guides(&inspection).unwrap();
        assert!(
            guides
                .marks
                .iter()
                .any(|m| m.id == created.id && m.mark == "B1")
        );

        // 3. Query Part List & Material Summary tables (#847).
        let (Reply::TableData(part_list), _) = crate::worker::tables::query(&TableQuery {
            store: store_dir.clone(),
            preset: TablePreset::PartList,
            scope_ids: None,
        })
        .unwrap() else {
            panic!("expected TableData");
        };
        assert_eq!(part_list.rows.len(), 1);
        assert_eq!(part_list.rows[0][0], "B1");

        // 4. Create drawing with 2 views + Part List table.
        let (Reply::DrawingCanvas(canvas), _) = create_drawing(CreateDrawingRequest {
            store: store_dir.clone(),
            actor: None,
            name: "BEAM B1".into(),
            kind: DrawingKind::SinglePart,
            assembly_name: None,
            element_ids: vec![created.id],
            plane: "front".into(),
            sheet_size: Sheet::A3,
            scale_denominator: Some(20.0),
            project: "DEMO".into(),
            author: "TEST".into(),
            include_second_view: true,
            include_part_list: true,
        })
        .unwrap() else {
            panic!("expected DrawingCanvas");
        };
        assert_eq!(canvas.views.len(), 2);
        assert_eq!(canvas.extras.tables.len(), 1);
        assert_eq!(canvas.parts.len(), 1);
        assert_eq!(canvas.parts[0].mark.as_deref(), Some("B1"));

        // 5. Add a section view, model-scale dimension, and leader mark.
        let primary_id = canvas.head.primary.id;
        let mut extras = canvas.extras.clone();
        extras.dimensions.push(ViewDimension {
            id: "dim-1".into(),
            view_id: primary_id,
            orientation: DimOrientation::Horizontal,
            from_rel_mm: [0.0, 0.0],
            to_rel_mm: [150.0, 0.0],
            vertex_rel_mm: None,
            offset_mm: 12.0,
            decimal_places: 0,
            prefix: String::new(),
            suffix: String::new(),
            units: crate::drawing::extras::DimUnits::Millimetres,
            arrow_style: DimArrowStyle::Tick,
            text_height_mm: 2.8,
            text_placement: crate::drawing::extras::DimTextPlacement::Above,
            show_value: true,
            override_text: String::new(),
            fixed: false,
        });
        extras.marks.push(DrawingMark {
            id: "mrk-1".into(),
            view_id: primary_id,
            element_id: Some(created.id),
            anchor_rel_mm: [50.0, 5.0],
            text_rel_mm: [70.0, 22.0],
            text: "B1 - 150X300".into(),
            text_height_mm: 3.0,
            frame: MarkFrame::Box,
            leader: crate::drawing::extras::LeaderMode::Always,
            background_opaque: true,
        });
        let (Reply::DrawingCanvas(updated), _) = save_views(SaveDrawingViews {
            directory: canvas.directory.clone(),
            model_store: Some(store_dir.clone()),
            expected: canvas.head.revision_id,
            actor: None,
            views: canvas
                .views
                .iter()
                .filter(|v| v.kind == CanvasViewKind::Placed)
                .map(|v| EditableView {
                    id: Some(v.id),
                    plane: v.plane.clone().unwrap_or_else(|| "top".into()),
                    scale_denominator: v.scale_denominator,
                    origin: v.origin,
                    title: v.title.clone(),
                    center_at_origin: false,
                })
                .collect(),
            sections: vec![EditableSection {
                id: None,
                plane: "right".into(),
                cut_mm: 1500.0,
                side: "positive".into(),
                scale_denominator: 20.0,
                origin: [60.0, 120.0],
                title: Some("SECTION A-A".into()),
                center_at_origin: false,
            }],
            details: Vec::new(),
            extras: Some(extras),
        })
        .unwrap() else {
            panic!("expected DrawingCanvas");
        };
        assert_eq!(updated.views.len(), 3);
        assert!(updated.extras.dimensions.iter().any(|d| d.id == "dim-1"));
        assert!(
            updated
                .extras
                .dimensions
                .iter()
                .any(|d| d.id.starts_with("auto-overall-"))
        );
        assert_eq!(updated.extras.marks.len(), 1);

        // 6. Export extended SVG & PDF including views, section, dim, mark & table!
        let svg_out = store_dir.join("out.svg");
        let pdf_out = store_dir.join("out.pdf");
        let (Reply::DrawingExported(svg_bytes), _) = export_sheet(DrawingSheetExport {
            directory: updated.directory.clone(),
            expected: updated.head.revision_id,
            actor: None,
            format: Format::Svg,
            destination: svg_out.clone(),
            publish_first: true,
        })
        .unwrap() else {
            panic!("expected svg export");
        };
        assert!(svg_bytes > 500);
        let svg_text = std::fs::read_to_string(&svg_out).unwrap();
        assert!(svg_text.contains("class=\"drawingtable\""));
        assert!(svg_text.contains("class=\"viewdimension\""));
        assert!(svg_text.contains("class=\"partmark\""));

        let (Reply::DrawingExported(pdf_bytes), _) = export_sheet(DrawingSheetExport {
            directory: updated.directory.clone(),
            expected: updated.head.revision_id,
            actor: None,
            format: Format::Pdf,
            destination: pdf_out.clone(),
            publish_first: false,
        })
        .unwrap() else {
            panic!("expected pdf export");
        };
        assert!(pdf_bytes > 500);
        let pdf_raw = std::fs::read(&pdf_out).unwrap();
        assert!(pdf_raw.starts_with(b"%PDF-1.4"));

        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn plate_only_single_part_drawing_resolves_edges_and_exports_svg_pdf() {
        use crate::part_creation::Outline;
        steel::layer::install();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_dir =
            std::env::temp_dir().join(format!("bc-plate-draw-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&store_dir).unwrap();

        let plate = create(&NewPart {
            store: store_dir.clone(),
            actor: None,
            name: Some("END PLATE".into()),
            class: 1,
            material: None,
            plane: None,
            shape: Shape::Plate {
                outline: Outline::Rectangle {
                    width_mm: 400.0,
                    length_mm: 300.0,
                },
                thickness_mm: 16.0,
                thickness_side: None,
            },
        })
        .unwrap();

        let (Reply::DrawingCanvas(canvas), _) = create_drawing(CreateDrawingRequest {
            store: store_dir.clone(),
            actor: None,
            name: "PLATE P1".into(),
            kind: DrawingKind::SinglePart,
            assembly_name: None,
            element_ids: vec![plate.id],
            plane: "top".into(),
            sheet_size: Sheet::A4,
            scale_denominator: Some(10.0),
            project: "DEMO".into(),
            author: "TEST".into(),
            include_second_view: true,
            include_part_list: true,
        })
        .unwrap() else {
            panic!("expected DrawingCanvas");
        };

        assert!(canvas.extras.plate_only);
        assert_eq!(canvas.views.len(), 2);
        assert!(
            !canvas.views[0].edges.is_empty(),
            "primary view must project plate geometry"
        );
        assert!(
            !canvas.views[1].edges.is_empty(),
            "secondary view must project plate geometry"
        );
        assert_eq!(canvas.extras.tables.len(), 1);

        let svg_out = store_dir.join("plate.svg");
        let pdf_out = store_dir.join("plate.pdf");
        let (Reply::DrawingExported(svg_bytes), _) = export_sheet(DrawingSheetExport {
            directory: canvas.directory.clone(),
            expected: canvas.head.revision_id,
            actor: None,
            format: Format::Svg,
            destination: svg_out.clone(),
            publish_first: false,
        })
        .unwrap() else {
            panic!("expected svg export");
        };
        assert!(svg_bytes > 400);
        let svg_text = std::fs::read_to_string(&svg_out).unwrap();
        assert!(svg_text.contains("class=\"drawingtable\""));
        assert!(svg_text.contains("class=\"body\""));

        let (Reply::DrawingExported(pdf_bytes), _) = export_sheet(DrawingSheetExport {
            directory: canvas.directory.clone(),
            expected: canvas.head.revision_id,
            actor: None,
            format: Format::Pdf,
            destination: pdf_out.clone(),
            publish_first: false,
        })
        .unwrap() else {
            panic!("expected pdf export");
        };
        assert!(pdf_bytes > 400);
        assert!(std::fs::read(&pdf_out).unwrap().starts_with(b"%PDF-1.4"));

        let _ = std::fs::remove_dir_all(&store_dir);
    }
}
