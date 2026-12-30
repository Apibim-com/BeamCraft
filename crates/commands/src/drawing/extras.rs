// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Interactive drawing sheet extensions stored beside a verified `DocumentStore`:
//! model-scale view dimensions, part marks with leaders, section cut callout traces
//! and inserted schedule/BOM tables (#847).

use beamcraft_engine::drawing::sheet::{SheetOverlayLayer, SheetOverlayText};
use beamcraft_model::error::ErrorCode;
use beamcraft_model::id::{DrawingViewId, ElementId};
use serde::{Deserialize, Serialize};
use session::Refusal;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

/// File name stored inside a drawing document directory beside `blobs/` and `revisions/`.
pub const EXTRAS_FILE: &str = "drawing-extras.json";
/// Hard byte cap when reading or writing `drawing-extras.json`.
pub const MAX_EXTRAS_BYTES: usize = 1024 * 1024;
/// Maximum number of view dimensions per drawing.
pub const MAX_VIEW_DIMENSIONS: usize = 256;
/// Maximum number of leader marks per drawing.
pub const MAX_DRAWING_MARKS: usize = 256;
/// Maximum number of section callout traces per drawing.
pub const MAX_SECTION_CALLOUTS: usize = 32;
/// Maximum number of inserted tables per drawing.
pub const MAX_DRAWING_TABLES: usize = 16;

/// Category of structural detailing drawing (Tekla-style classification).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingKind {
    /// Single-part workshop drawing (W).
    #[default]
    SinglePart,
    /// Assembly workshop drawing (A).
    Assembly,
    /// General arrangement drawing (GA).
    GeneralArrangement,
}

impl DrawingKind {
    /// Short display badge.
    pub const fn badge(self) -> &'static str {
        match self {
            Self::SinglePart => "W",
            Self::Assembly => "A",
            Self::GeneralArrangement => "GA",
        }
    }

    /// Human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::SinglePart => "Single-part",
            Self::Assembly => "Assembly",
            Self::GeneralArrangement => "General arrangement",
        }
    }
}

/// Orientation of a model-scale linear dimension attached to a drawing view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimOrientation {
    /// Measures horizontal X span between the two anchors.
    Horizontal,
    /// Measures vertical Y span between the two anchors.
    Vertical,
    /// Measures true aligned distance between the two anchors.
    #[default]
    Aligned,
}

impl DimOrientation {
    /// Human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "Horizontal",
            Self::Vertical => "Vertical",
            Self::Aligned => "Aligned",
        }
    }
}

/// One model-scale dimension attached to a drawing view (moves with the view).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewDimension {
    /// Stable identifier within the extras file.
    pub id: String,
    /// Owning view (primary, placed, section or detail).
    #[serde(with = "crate::drawing::operations::view_id")]
    pub view_id: DrawingViewId,
    /// Measurement direction.
    pub orientation: DimOrientation,
    /// First measured point in paper mm relative to the owning view's paper origin.
    pub from_rel_mm: [f64; 2],
    /// Second measured point in paper mm relative to the owning view's paper origin.
    pub to_rel_mm: [f64; 2],
    /// Signed offset of the dimension line from the measured endpoints in paper mm.
    pub offset_mm: f64,
    /// Decimal places for the millimetre label (0..=3).
    pub decimal_places: u8,
    /// Optional prefix (for example `Ø`).
    #[serde(default)]
    pub prefix: String,
    /// Optional suffix.
    #[serde(default)]
    pub suffix: String,
}

/// Frame drawn around a part mark's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkFrame {
    /// Plain text on a leader shelf.
    #[default]
    Underline,
    /// Text enclosed in a rectangular box.
    Box,
    /// Text without box or shelf.
    None,
}

impl MarkFrame {
    /// Human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Underline => "Shelf",
            Self::Box => "Box",
            Self::None => "Plain",
        }
    }
}

/// One part or assembly mark with a leader line attached to a drawing view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingMark {
    /// Stable identifier within the extras file.
    pub id: String,
    /// Owning view (moves with the view).
    #[serde(with = "crate::drawing::operations::view_id")]
    pub view_id: DrawingViewId,
    /// Optional model element this mark points at.
    #[serde(default, with = "crate::view::identity::optional")]
    pub element_id: Option<ElementId>,
    /// Point on the element in paper mm relative to the view origin.
    pub anchor_rel_mm: [f64; 2],
    /// Label position in paper mm relative to the view origin.
    pub text_rel_mm: [f64; 2],
    /// Displayed mark text (for example `B1`, `B1 - IPE200`).
    pub text: String,
    /// Text height in paper mm.
    pub text_height_mm: f64,
    /// Leader frame style.
    pub frame: MarkFrame,
}

/// Section cut line and direction arrows drawn on a parent view for a placed section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionCallout {
    /// Stable identifier within the extras file.
    pub id: String,
    /// Parent view where the cut line is drawn.
    #[serde(with = "crate::drawing::operations::view_id")]
    pub parent_view_id: DrawingViewId,
    /// Section view this callout corresponds to.
    #[serde(with = "crate::drawing::operations::view_id")]
    pub section_id: DrawingViewId,
    /// First endpoint of the cut line relative to the parent view origin (paper mm).
    pub a_rel_mm: [f64; 2],
    /// Second endpoint of the cut line relative to the parent view origin (paper mm).
    pub b_rel_mm: [f64; 2],
    /// Callout letter or short label (for example `A`, `B`, `1`).
    pub label: String,
    /// Viewing direction sign (`+1.0` or `-1.0`) perpendicular to `a -> b`.
    pub arrow_side: f64,
}

/// Data source backing a table inserted onto a drawing sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingTableSource {
    /// Grouped part specification.
    PartList,
    /// Material summary (BOM).
    MaterialSummary,
    /// Assembly list.
    AssemblyList,
    /// Saved I05 schedule template by name.
    Schedule {
        /// Template name stored in the model.
        name: String,
    },
    /// User-authored static table (notes, revision log, etc.).
    Custom,
}

/// Which model elements a live table summarizes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingTableScope {
    /// Only the elements shown in this drawing.
    #[default]
    DrawingElements,
    /// Every element in the model revision.
    WholeModel,
}

/// One table placed on the drawing sheet in paper coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingTable {
    /// Stable identifier within the extras file.
    pub id: String,
    /// Table heading drawn above the column headers when `show_title` is true.
    pub title: String,
    /// Data source used to build and refresh the table.
    pub source: DrawingTableSource,
    /// Whether the table covers the drawing's elements or the whole model.
    pub scope: DrawingTableScope,
    /// Top-left corner of the table in paper millimetres (Y-up).
    pub origin_mm: [f64; 2],
    /// Column headers.
    pub headers: Vec<String>,
    /// Column widths in paper millimetres, parallel to `headers`.
    pub col_widths_mm: Vec<f64>,
    /// Body cell values, row by row.
    pub rows: Vec<Vec<String>>,
    /// Optional totals row.
    pub totals: Option<Vec<String>>,
    /// Body row height in paper mm.
    pub row_height_mm: f64,
    /// Header row height in paper mm.
    pub header_height_mm: f64,
    /// Cell text height in paper mm.
    pub text_height_mm: f64,
    /// Whether to draw the table title bar.
    pub show_title: bool,
}

impl DrawingTable {
    /// Total width of the table in paper millimetres.
    pub fn total_width_mm(&self) -> f64 {
        self.col_widths_mm.iter().copied().sum::<f64>().max(20.0)
    }

    /// Total height of the table in paper millimetres.
    pub fn total_height_mm(&self) -> f64 {
        let title_h = if self.show_title {
            self.header_height_mm
        } else {
            0.0
        };
        let header_h = if self.headers.is_empty() {
            0.0
        } else {
            self.header_height_mm
        };
        let body_h = self.rows.len() as f64 * self.row_height_mm;
        let total_h = if self.totals.is_some() {
            self.row_height_mm
        } else {
            0.0
        };
        (title_h + header_h + body_h + total_h).max(self.row_height_mm)
    }

    /// Computes sensible default column widths in paper millimetres from the content.
    pub fn default_widths(headers: &[String], rows: &[Vec<String>], text_h: f64) -> Vec<f64> {
        let char_w = text_h * 0.72;
        headers
            .iter()
            .enumerate()
            .map(|(col, header)| {
                let mut max_chars = header.chars().count();
                for row in rows {
                    if let Some(cell) = row.get(col) {
                        max_chars = max_chars.max(cell.chars().count());
                    }
                }
                ((max_chars as f64 * char_w) + 5.0).clamp(12.0, 52.0)
            })
            .collect()
    }
}

/// Complete per-drawing interactive extensions stored in `drawing-extras.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingExtras {
    /// Classification of the drawing.
    #[serde(default)]
    pub kind: DrawingKind,
    /// Optional source assembly label for assembly drawings.
    #[serde(default)]
    pub assembly_name: Option<String>,
    /// Additional model parts drawn in every view (plates, extra assembly parts, or full GA
    /// subjects beyond the D04 member-only cap).
    #[serde(default, with = "crate::view::identity::list")]
    pub extra_part_ids: Vec<ElementId>,
    /// When true (for a single-part plate drawing), only `extra_part_ids` are drawn and the
    /// D01 placeholder member is omitted from views and tables.
    #[serde(default)]
    pub plate_only: bool,
    /// Whether automatic per-member position marks are shown on the interactive canvas.
    #[serde(default = "default_true")]
    pub show_auto_marks: bool,
    /// Model-scale dimensions attached to views.
    #[serde(default)]
    pub dimensions: Vec<ViewDimension>,
    /// Part and assembly marks with leaders attached to views.
    #[serde(default)]
    pub marks: Vec<DrawingMark>,
    /// Section cut line callouts drawn on parent views.
    #[serde(default)]
    pub section_callouts: Vec<SectionCallout>,
    /// Tables placed on the sheet.
    #[serde(default)]
    pub tables: Vec<DrawingTable>,
}

fn default_true() -> bool {
    true
}

impl Default for DrawingExtras {
    fn default() -> Self {
        Self {
            kind: DrawingKind::SinglePart,
            assembly_name: None,
            extra_part_ids: Vec::new(),
            plate_only: false,
            show_auto_marks: true,
            dimensions: Vec::new(),
            marks: Vec::new(),
            section_callouts: Vec::new(),
            tables: Vec::new(),
        }
    }
}

impl DrawingExtras {
    /// Reads `drawing-extras.json` from `directory`, returning default empty extras when
    /// the file has not been written yet.
    pub fn load(directory: &Path) -> Result<Self, Refusal> {
        let path = directory.join(EXTRAS_FILE);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => {
                return Err(Refusal::new(
                    ErrorCode::BackendUnavailable,
                    "drawing extras could not be read",
                ));
            }
        };
        if bytes.len() > MAX_EXTRAS_BYTES {
            return Err(Refusal::new(
                ErrorCode::LimitExceeded,
                "drawing extras exceed size cap",
            ));
        }
        serde_json::from_slice(&bytes).map_err(|_| {
            Refusal::new(
                ErrorCode::IntegrityError,
                "drawing extras file is malformed",
            )
        })
    }

    /// Validates bounds and atomically persists `drawing-extras.json` inside `directory`.
    pub fn save(&self, directory: &Path) -> Result<(), Refusal> {
        if self.dimensions.len() > MAX_VIEW_DIMENSIONS
            || self.marks.len() > MAX_DRAWING_MARKS
            || self.section_callouts.len() > MAX_SECTION_CALLOUTS
            || self.tables.len() > MAX_DRAWING_TABLES
        {
            return Err(Refusal::new(
                ErrorCode::LimitExceeded,
                "drawing extras exceed item count limit",
            ));
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| {
            Refusal::new(
                ErrorCode::IntegrityError,
                "drawing extras could not be encoded",
            )
        })?;
        if bytes.len() > MAX_EXTRAS_BYTES {
            return Err(Refusal::new(
                ErrorCode::LimitExceeded,
                "drawing extras exceed size cap",
            ));
        }
        let final_path = directory.join(EXTRAS_FILE);
        let temp_path = directory.join(format!("{EXTRAS_FILE}.tmp"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp_path)
            .map_err(|_| {
                Refusal::new(
                    ErrorCode::BackendUnavailable,
                    "drawing extras temporary file could not be created",
                )
            })?;
        if file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .is_err()
        {
            drop(file);
            let _ = std::fs::remove_file(&temp_path);
            return Err(Refusal::new(
                ErrorCode::BackendUnavailable,
                "drawing extras could not be written",
            ));
        }
        drop(file);
        std::fs::rename(&temp_path, &final_path).map_err(|_| {
            let _ = std::fs::remove_file(&temp_path);
            Refusal::new(
                ErrorCode::BackendUnavailable,
                "drawing extras could not be installed",
            )
        })
    }

    /// Resolves all interactive dimensions, leader marks, section callout traces and tables
    /// into deterministic paper-millimetre vector layers for SVG and PDF sheet export.
    pub fn to_overlay_layers(
        &self,
        view_frames: &BTreeMap<DrawingViewId, ([f64; 2], f64)>,
    ) -> Vec<SheetOverlayLayer> {
        let mut layers = Vec::new();
        if let Some(layer) = self.section_callout_layer(view_frames) {
            layers.push(layer);
        }
        if let Some(layer) = self.dimension_layer(view_frames) {
            layers.push(layer);
        }
        if let Some(layer) = self.mark_layer(view_frames) {
            layers.push(layer);
        }
        for table in &self.tables {
            layers.push(table_layer(table));
        }
        layers
    }

    fn section_callout_layer(
        &self,
        view_frames: &BTreeMap<DrawingViewId, ([f64; 2], f64)>,
    ) -> Option<SheetOverlayLayer> {
        let mut strokes = Vec::new();
        let mut texts = Vec::new();
        for callout in &self.section_callouts {
            let Some(&(origin, _)) = view_frames.get(&callout.parent_view_id) else {
                continue;
            };
            let a = [
                origin[0] + callout.a_rel_mm[0],
                origin[1] + callout.a_rel_mm[1],
            ];
            let b = [
                origin[0] + callout.b_rel_mm[0],
                origin[1] + callout.b_rel_mm[1],
            ];
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let len = dx.hypot(dy);
            if !len.is_finite() || len < 0.5 {
                continue;
            }
            let ux = dx / len;
            let uy = dy / len;
            let sign = if callout.arrow_side >= 0.0 { 1.0 } else { -1.0 };
            let nx = -uy * sign;
            let ny = ux * sign;

            // Main cut line.
            strokes.push([a, b]);
            // Arrow stems + arrowheads at both ends indicating viewing direction.
            let arrow_len = 6.0;
            let head_len = 2.5;
            let head_w = 1.0;
            for pt in [a, b] {
                let tip = [pt[0] + nx * arrow_len, pt[1] + ny * arrow_len];
                strokes.push([pt, tip]);
                let back = [tip[0] - nx * head_len, tip[1] - ny * head_len];
                strokes.push([tip, [back[0] + ux * head_w, back[1] + uy * head_w]]);
                strokes.push([tip, [back[0] - ux * head_w, back[1] - uy * head_w]]);
                texts.push(SheetOverlayText {
                    text: callout.label.clone(),
                    origin_mm: [tip[0] + nx * 1.5 - 1.5, tip[1] + ny * 1.5 - 1.5],
                    height_mm: 3.5,
                });
            }
        }
        if strokes.is_empty() && texts.is_empty() {
            return None;
        }
        Some(SheetOverlayLayer {
            class: "sectioncallout",
            dash: Some(&[4.0, 1.5, 0.8, 1.5]),
            strokes,
            texts,
        })
    }

    fn dimension_layer(
        &self,
        view_frames: &BTreeMap<DrawingViewId, ([f64; 2], f64)>,
    ) -> Option<SheetOverlayLayer> {
        let mut strokes = Vec::new();
        let mut texts = Vec::new();
        for dim in &self.dimensions {
            let Some(&(origin, scale)) = view_frames.get(&dim.view_id) else {
                continue;
            };
            let a = [
                origin[0] + dim.from_rel_mm[0],
                origin[1] + dim.from_rel_mm[1],
            ];
            let b = [origin[0] + dim.to_rel_mm[0], origin[1] + dim.to_rel_mm[1]];
            let Some((la, lb, model_mm)) =
                dimension_geometry(a, b, dim.orientation, dim.offset_mm, scale)
            else {
                continue;
            };
            // Extension lines with gap and overshoot.
            strokes.push(witness_segment(a, la));
            strokes.push(witness_segment(b, lb));
            // Dimension line.
            strokes.push([la, lb]);
            // Tick/arrow heads.
            let dx = lb[0] - la[0];
            let dy = lb[1] - la[1];
            let len = dx.hypot(dy);
            if len > 0.1 {
                let ux = dx / len;
                let uy = dy / len;
                let nx = -uy;
                let ny = ux;
                let head = 2.5_f64.min(len * 0.4);
                let wing = head * 0.33;
                strokes.push([
                    la,
                    [la[0] + ux * head + nx * wing, la[1] + uy * head + ny * wing],
                ]);
                strokes.push([
                    la,
                    [la[0] + ux * head - nx * wing, la[1] + uy * head - ny * wing],
                ]);
                strokes.push([
                    lb,
                    [lb[0] - ux * head + nx * wing, lb[1] - uy * head + ny * wing],
                ]);
                strokes.push([
                    lb,
                    [lb[0] - ux * head - nx * wing, lb[1] - uy * head - ny * wing],
                ]);
                let label = format!(
                    "{}{:.*}{}",
                    dim.prefix,
                    usize::from(dim.decimal_places.min(3)),
                    model_mm,
                    dim.suffix
                );
                let text_h = 2.8;
                let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
                let est_w = label.chars().count() as f64 * text_h * 0.65;
                let text_origin = [
                    mid[0] + nx * 1.5 - est_w * 0.5,
                    mid[1] + ny * 1.5 - text_h * 0.25,
                ];
                texts.push(SheetOverlayText {
                    text: label,
                    origin_mm: text_origin,
                    height_mm: text_h,
                });
            }
        }
        if strokes.is_empty() && texts.is_empty() {
            return None;
        }
        Some(SheetOverlayLayer {
            class: "viewdimension",
            dash: None,
            strokes,
            texts,
        })
    }

    fn mark_layer(
        &self,
        view_frames: &BTreeMap<DrawingViewId, ([f64; 2], f64)>,
    ) -> Option<SheetOverlayLayer> {
        let mut strokes = Vec::new();
        let mut texts = Vec::new();
        for mark in &self.marks {
            let Some(&(origin, _)) = view_frames.get(&mark.view_id) else {
                continue;
            };
            let anchor = [
                origin[0] + mark.anchor_rel_mm[0],
                origin[1] + mark.anchor_rel_mm[1],
            ];
            let pos = [
                origin[0] + mark.text_rel_mm[0],
                origin[1] + mark.text_rel_mm[1],
            ];
            let h = mark.text_height_mm.clamp(1.8, 10.0);
            let est_w = (mark.text.chars().count().max(1) as f64 * h * 0.72 + 2.5).max(8.0);
            let dir = if pos[0] >= anchor[0] { 1.0 } else { -1.0 };
            let shelf_end = [pos[0] + dir * est_w, pos[1]];
            let text_x = pos[0].min(shelf_end[0]) + 1.2;

            // Leader segment + small anchor diamond.
            strokes.push([anchor, pos]);
            let d = 0.7;
            strokes.push([[anchor[0] - d, anchor[1]], [anchor[0], anchor[1] + d]]);
            strokes.push([[anchor[0], anchor[1] + d], [anchor[0] + d, anchor[1]]]);
            strokes.push([[anchor[0] + d, anchor[1]], [anchor[0], anchor[1] - d]]);
            strokes.push([[anchor[0], anchor[1] - d], [anchor[0] - d, anchor[1]]]);

            match mark.frame {
                MarkFrame::Underline => {
                    strokes.push([pos, shelf_end]);
                    texts.push(SheetOverlayText {
                        text: mark.text.clone(),
                        origin_mm: [text_x, pos[1] + 1.0],
                        height_mm: h,
                    });
                }
                MarkFrame::Box => {
                    let x0 = pos[0].min(shelf_end[0]);
                    let x1 = pos[0].max(shelf_end[0]);
                    let y0 = pos[1];
                    let y1 = pos[1] + h + 2.2;
                    strokes.push([[x0, y0], [x1, y0]]);
                    strokes.push([[x1, y0], [x1, y1]]);
                    strokes.push([[x1, y1], [x0, y1]]);
                    strokes.push([[x0, y1], [x0, y0]]);
                    texts.push(SheetOverlayText {
                        text: mark.text.clone(),
                        origin_mm: [x0 + 1.2, y0 + 1.1],
                        height_mm: h,
                    });
                }
                MarkFrame::None => {
                    texts.push(SheetOverlayText {
                        text: mark.text.clone(),
                        origin_mm: [text_x, pos[1] + 0.8],
                        height_mm: h,
                    });
                }
            }
        }
        if strokes.is_empty() && texts.is_empty() {
            return None;
        }
        Some(SheetOverlayLayer {
            class: "partmark",
            dash: None,
            strokes,
            texts,
        })
    }
}

/// Computes dimension-line endpoints `[la, lb]` in paper mm and the true model-space
/// measurement in millimetres.
pub fn dimension_geometry(
    a: [f64; 2],
    b: [f64; 2],
    orientation: DimOrientation,
    offset_mm: f64,
    scale_denominator: f64,
) -> Option<([f64; 2], [f64; 2], f64)> {
    let scale = if scale_denominator.is_finite() && scale_denominator > 0.0 {
        scale_denominator
    } else {
        1.0
    };
    match orientation {
        DimOrientation::Horizontal => {
            let span = (b[0] - a[0]).abs();
            if span < 0.05 {
                return None;
            }
            let base_y = if offset_mm >= 0.0 {
                a[1].max(b[1])
            } else {
                a[1].min(b[1])
            };
            let y = base_y + offset_mm;
            Some(([a[0], y], [b[0], y], span * scale))
        }
        DimOrientation::Vertical => {
            let span = (b[1] - a[1]).abs();
            if span < 0.05 {
                return None;
            }
            let base_x = if offset_mm >= 0.0 {
                a[0].max(b[0])
            } else {
                a[0].min(b[0])
            };
            let x = base_x + offset_mm;
            Some(([x, a[1]], [x, b[1]], span * scale))
        }
        DimOrientation::Aligned => {
            let dx = b[0] - a[0];
            let dy = b[1] - a[1];
            let span = dx.hypot(dy);
            if !span.is_finite() || span < 0.05 {
                return None;
            }
            let nx = -dy / span;
            let ny = dx / span;
            let la = [a[0] + nx * offset_mm, a[1] + ny * offset_mm];
            let lb = [b[0] + nx * offset_mm, b[1] + ny * offset_mm];
            Some((la, lb, span * scale))
        }
    }
}

fn witness_segment(anchor: [f64; 2], tip: [f64; 2]) -> [[f64; 2]; 2] {
    let dx = tip[0] - anchor[0];
    let dy = tip[1] - anchor[1];
    let len = dx.hypot(dy);
    if !len.is_finite() || len <= 2.5 {
        return [anchor, tip];
    }
    let ux = dx / len;
    let uy = dy / len;
    [
        [anchor[0] + ux * 1.2, anchor[1] + uy * 1.2],
        [tip[0] + ux * 1.5, tip[1] + uy * 1.5],
    ]
}

fn table_layer(table: &DrawingTable) -> SheetOverlayLayer {
    let mut strokes = Vec::new();
    let mut texts = Vec::new();
    let x0 = table.origin_mm[0];
    let y_top = table.origin_mm[1];
    let width = table.total_width_mm();
    let total_h = table.total_height_mm();
    let y_bottom = y_top - total_h;
    let text_h = table.text_height_mm.clamp(1.6, 6.0);
    let pad_x = 1.5;

    // Outer border.
    strokes.push([[x0, y_top], [x0 + width, y_top]]);
    strokes.push([[x0 + width, y_top], [x0 + width, y_bottom]]);
    strokes.push([[x0 + width, y_bottom], [x0, y_bottom]]);
    strokes.push([[x0, y_bottom], [x0, y_top]]);

    let mut y = y_top;
    if table.show_title {
        let next_y = y - table.header_height_mm;
        strokes.push([[x0, next_y], [x0 + width, next_y]]);
        let baseline = next_y + (table.header_height_mm - text_h) * 0.5;
        texts.push(SheetOverlayText {
            text: table.title.clone(),
            origin_mm: [x0 + pad_x, baseline],
            height_mm: text_h * 1.08,
        });
        y = next_y;
    }

    let grid_top = y;
    // Column vertical dividers (from below title bar to bottom).
    let mut col_x = x0;
    for w in &table.col_widths_mm {
        col_x += *w;
        if col_x < x0 + width - 0.1 {
            strokes.push([[col_x, grid_top], [col_x, y_bottom]]);
        }
    }

    // Header row.
    if !table.headers.is_empty() {
        let next_y = y - table.header_height_mm;
        strokes.push([[x0, next_y], [x0 + width, next_y]]);
        let baseline = next_y + (table.header_height_mm - text_h) * 0.5;
        let mut cx = x0;
        for (idx, header) in table.headers.iter().enumerate() {
            let col_w = table.col_widths_mm.get(idx).copied().unwrap_or(20.0);
            let clipped = clip_text_to_width(header, col_w - pad_x * 2.0, text_h);
            texts.push(SheetOverlayText {
                text: clipped,
                origin_mm: [cx + pad_x, baseline],
                height_mm: text_h,
            });
            cx += col_w;
        }
        y = next_y;
    }

    // Body rows.
    for row in &table.rows {
        let next_y = y - table.row_height_mm;
        strokes.push([[x0, next_y], [x0 + width, next_y]]);
        let baseline = next_y + (table.row_height_mm - text_h) * 0.5;
        let mut cx = x0;
        for (idx, col_w) in table.col_widths_mm.iter().enumerate() {
            if let Some(cell) = row.get(idx)
                && !cell.is_empty()
            {
                let clipped = clip_text_to_width(cell, *col_w - pad_x * 2.0, text_h);
                texts.push(SheetOverlayText {
                    text: clipped,
                    origin_mm: [cx + pad_x, baseline],
                    height_mm: text_h,
                });
            }
            cx += *col_w;
        }
        y = next_y;
    }

    // Totals row.
    if let Some(totals) = &table.totals {
        let next_y = y - table.row_height_mm;
        let baseline = next_y + (table.row_height_mm - text_h) * 0.5;
        let mut cx = x0;
        for (idx, col_w) in table.col_widths_mm.iter().enumerate() {
            if let Some(cell) = totals.get(idx)
                && !cell.is_empty()
            {
                let clipped = clip_text_to_width(cell, *col_w - pad_x * 2.0, text_h);
                texts.push(SheetOverlayText {
                    text: clipped,
                    origin_mm: [cx + pad_x, baseline],
                    height_mm: text_h,
                });
            }
            cx += *col_w;
        }
    }

    SheetOverlayLayer {
        class: "drawingtable",
        dash: None,
        strokes,
        texts,
    }
}

fn clip_text_to_width(text: &str, max_width_mm: f64, text_h: f64) -> String {
    let char_w = (text_h * 0.68).max(0.5);
    let max_chars = (max_width_mm / char_w).floor().max(1.0) as usize;
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}
