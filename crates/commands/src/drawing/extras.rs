// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Interactive drawing sheet extensions stored beside a verified `DocumentStore`:
//! 3-level drawing/view/object properties (orientation, status flags, revisions,
//! grid & representation settings, automatic dimensioning & mark composition),
//! model-scale view dimensions, part marks with leaders, section cut callout traces
//! and inserted schedule/BOM tables (#847).

use beamcraft_engine::drawing::sheet::{
    SheetOverlayLayer, SheetOverlayText, TITLE_BLOCK_HEIGHT_MM, TITLE_BLOCK_WIDTH_MM,
};
use beamcraft_model::error::ErrorCode;
use beamcraft_model::id::{DrawingViewId, ElementId};
use beamcraft_model::sheet::Sheet;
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
/// Maximum number of revision rows per drawing.
pub const MAX_REVISIONS: usize = 32;

/// Category of structural detailing drawing.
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

/// Screen colour mode for drawing display (switched via `B` or sheet properties).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingColorMode {
    /// Full engineering colour mode.
    #[default]
    Color,
    /// Grayscale engineering view.
    Grayscale,
    /// High-contrast monochrome print preview.
    BlackAndWhite,
}

impl DrawingColorMode {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Color => "Color",
            Self::Grayscale => "Grayscale",
            Self::BlackAndWhite => "Black & white",
        }
    }

    /// Cycles to the next colour mode (`B` shortcut).
    pub const fn next(self) -> Self {
        match self {
            Self::Color => Self::Grayscale,
            Self::Grayscale => Self::BlackAndWhite,
            Self::BlackAndWhite => Self::Color,
        }
    }
}

/// Where circular axis bubbles appear along projected grid lines in a drawing view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GridBubbleMode {
    /// Axis bubbles at both ends of every grid line.
    #[default]
    Both,
    /// Axis bubbles only at the start end.
    Start,
    /// Axis bubbles only at the far end.
    End,
    /// Grid lines without bubbles.
    None,
}

impl GridBubbleMode {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Both => "Both ends",
            Self::Start => "Start only",
            Self::End => "End only",
            Self::None => "No bubbles",
        }
    }
}

/// Representation of steel parts inside a drawing view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartRepresentation {
    /// Exact solid projection edges.
    #[default]
    Exact,
    /// Simplified outer outline.
    Outline,
    /// Stick / centreline symbol.
    Symbol,
}

impl PartRepresentation {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Exact => "Exact",
            Self::Outline => "Outline",
            Self::Symbol => "Symbol",
        }
    }
}

/// Stroke pattern for a drawing line category (Tekla-style line settings).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineStyle {
    /// Continuous solid line.
    #[default]
    Solid,
    /// Dashed line (standard for hidden / own hidden lines).
    Dashed,
    /// Dash-dot centre / reference line.
    DashDot,
    /// Fine dotted line.
    Dotted,
}

impl LineStyle {
    /// All line styles in UI order.
    pub const ALL: [Self; 4] = [Self::Solid, Self::Dashed, Self::DashDot, Self::Dotted];

    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Dashed => "Dashed",
            Self::DashDot => "Dash-dot",
            Self::Dotted => "Dotted",
        }
    }

    /// SVG/PDF dash pattern in paper millimetres (`None` for continuous solid).
    pub const fn dash_mm(self) -> Option<&'static [f64]> {
        match self {
            Self::Solid => None,
            Self::Dashed => Some(&[2.5, 1.5]),
            Self::DashDot => Some(&[6.0, 1.8, 1.0, 1.8]),
            Self::Dotted => Some(&[0.6, 1.2]),
        }
    }
}

/// Engineering colour preset for drawing line categories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineColor {
    /// Classic black drafting ink.
    #[default]
    Black,
    /// Subtle dark grey (standard for hidden lines).
    Gray,
    /// Structural steel blue.
    Blue,
    /// Dark red.
    Red,
    /// Engineering green.
    Green,
    /// Cyan.
    Cyan,
    /// Magenta (classic reference / centre line colour).
    Magenta,
    /// Brown / amber.
    Brown,
}

impl LineColor {
    /// All colour presets in UI order.
    pub const ALL: [Self; 8] = [
        Self::Black,
        Self::Gray,
        Self::Blue,
        Self::Red,
        Self::Green,
        Self::Cyan,
        Self::Magenta,
        Self::Brown,
    ];

    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Black => "Black",
            Self::Gray => "Gray",
            Self::Blue => "Blue",
            Self::Red => "Red",
            Self::Green => "Green",
            Self::Cyan => "Cyan",
            Self::Magenta => "Magenta",
            Self::Brown => "Brown",
        }
    }

    /// RGB triplet for on-screen colour rendering.
    pub const fn rgb(self) -> [u8; 3] {
        match self {
            Self::Black => [15, 23, 42],
            Self::Gray => [100, 116, 139],
            Self::Blue => [3, 105, 161],
            Self::Red => [185, 28, 28],
            Self::Green => [21, 128, 61],
            Self::Cyan => [14, 116, 144],
            Self::Magenta => [162, 28, 175],
            Self::Brown => [161, 98, 7],
        }
    }
}

/// Visibility, stroke style and colour for one Tekla-style part line category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineAppearance {
    /// Whether this line category is drawn.
    #[serde(default = "default_true")]
    pub visible: bool,
    /// Stroke dash pattern.
    #[serde(default)]
    pub style: LineStyle,
    /// Display colour in colour mode.
    #[serde(default)]
    pub color: LineColor,
}

impl Default for LineAppearance {
    fn default() -> Self {
        Self {
            visible: true,
            style: LineStyle::Solid,
            color: LineColor::Black,
        }
    }
}

/// Tekla-style 4-type part line settings plus fillet / inner-contour radius toggle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartLinesSettings {
    /// 1. Visible lines (sharp outer contours of steel parts).
    #[serde(default = "default_visible_line")]
    pub visible_lines: LineAppearance,
    /// 2. Hidden lines (sharp edges occluded behind other parts).
    #[serde(default = "default_hidden_line")]
    pub hidden_lines: LineAppearance,
    /// 3. Own hidden lines (sharp edges occluded behind the part's own nearer face).
    #[serde(default = "default_own_hidden_line")]
    pub own_hidden_lines: LineAppearance,
    /// 4. Reference lines (part axis / centre reference line).
    #[serde(default = "default_reference_line")]
    pub reference_lines: LineAppearance,
    /// Show smooth fillet / inner-contour radius tessellation lines (OFF by default).
    #[serde(default)]
    pub show_fillet_lines: bool,
}

fn default_visible_line() -> LineAppearance {
    LineAppearance {
        visible: true,
        style: LineStyle::Solid,
        color: LineColor::Black,
    }
}

fn default_hidden_line() -> LineAppearance {
    LineAppearance {
        visible: false,
        style: LineStyle::Dashed,
        color: LineColor::Gray,
    }
}

fn default_own_hidden_line() -> LineAppearance {
    LineAppearance {
        visible: true,
        style: LineStyle::Dashed,
        color: LineColor::Gray,
    }
}

fn default_reference_line() -> LineAppearance {
    LineAppearance {
        visible: false,
        style: LineStyle::DashDot,
        color: LineColor::Magenta,
    }
}

impl Default for PartLinesSettings {
    fn default() -> Self {
        Self {
            visible_lines: default_visible_line(),
            hidden_lines: default_hidden_line(),
            own_hidden_lines: default_own_hidden_line(),
            reference_lines: default_reference_line(),
            show_fillet_lines: false,
        }
    }
}

/// Orientation / kind of a model-scale dimension attached to a drawing view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimOrientation {
    /// Measures horizontal X span between the two anchors.
    Horizontal,
    /// Measures vertical Y span between the two anchors.
    Vertical,
    /// Measures true aligned distance between the two anchors.
    #[default]
    Aligned,
    /// Measures the interior angle in degrees between two rays meeting at `vertex_rel_mm`.
    Angular,
    /// Measures circle radius (`R`) from centre (`from_rel_mm`) to rim (`to_rel_mm`).
    Radial,
    /// Measures circle diameter (`Ø`) from centre (`from_rel_mm`) to rim (`to_rel_mm`).
    Diameter,
}

impl DimOrientation {
    /// Human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "Horizontal",
            Self::Vertical => "Vertical",
            Self::Aligned => "Aligned",
            Self::Angular => "Angular",
            Self::Radial => "Radial",
            Self::Diameter => "Diameter",
        }
    }

    /// Whether this dimension is a linear span (`Horizontal`, `Vertical` or `Aligned`).
    pub const fn is_linear(self) -> bool {
        matches!(self, Self::Horizontal | Self::Vertical | Self::Aligned)
    }
}

/// Arrowhead terminator style for linear dimensions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimArrowStyle {
    /// Architectural / structural 45° diagonal tick (GOST / Tekla default).
    #[default]
    Tick,
    /// Classic pointed engineering arrow.
    FilledArrow,
    /// Filled dot terminator.
    Dot,
}

impl DimArrowStyle {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tick => "Slash tick",
            Self::FilledArrow => "Arrow",
            Self::Dot => "Dot",
        }
    }
}

/// Measurement units displayed on a dimension label.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimUnits {
    /// Millimetres (e.g. `5000`).
    #[default]
    Millimetres,
    /// Metres (e.g. `5.000`).
    Metres,
}

impl DimUnits {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Millimetres => "mm",
            Self::Metres => "m",
        }
    }
}

/// Text placement relative to the dimension line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DimTextPlacement {
    /// Text sits just above the dimension line.
    #[default]
    Above,
    /// Text sits centred on the dimension line.
    Centered,
}

impl DimTextPlacement {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Above => "Above line",
            Self::Centered => "On line",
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
    /// Optional vertex point in paper mm relative to view origin (used by `DimOrientation::Angular`).
    #[serde(default)]
    pub vertex_rel_mm: Option<[f64; 2]>,
    /// Signed offset of the dimension line from the measured endpoints in paper mm
    /// (or arc radius for `Angular`, leader extension for `Radial`/`Diameter`).
    pub offset_mm: f64,
    /// Decimal places for the numeric label (0..=3).
    pub decimal_places: u8,
    /// Optional prefix (for example `Ø`).
    #[serde(default)]
    pub prefix: String,
    /// Optional suffix.
    #[serde(default)]
    pub suffix: String,
    /// Units used to format the dimension value.
    #[serde(default)]
    pub units: DimUnits,
    /// Arrowhead terminator style.
    #[serde(default)]
    pub arrow_style: DimArrowStyle,
    /// Dimension text height in paper mm.
    #[serde(default = "default_dim_text_h")]
    pub text_height_mm: f64,
    /// Text placement relative to the dimension line.
    #[serde(default)]
    pub text_placement: DimTextPlacement,
    /// Whether to display the measured value (false hides numeric value).
    #[serde(default = "default_true")]
    pub show_value: bool,
    /// Optional manual override text replacing the numeric measurement.
    #[serde(default)]
    pub override_text: String,
    /// Fixed placement (skipped by automatic rearrange).
    #[serde(default)]
    pub fixed: bool,
}

impl ViewDimension {
    /// Formats the displayed text for `value` (millimetres for linear/radial/diameter, degrees for angular).
    pub fn format_label(&self, value: f64) -> String {
        if !self.override_text.trim().is_empty() {
            return format!(
                "{}{}{}",
                self.prefix,
                self.override_text.trim(),
                self.suffix
            );
        }
        if !self.show_value {
            return format!("{}{}", self.prefix, self.suffix);
        }
        if self.orientation == DimOrientation::Angular {
            let dec = usize::from(self.decimal_places.min(2));
            let deg_suffix = if self.suffix.is_empty() {
                "°"
            } else {
                self.suffix.as_str()
            };
            return format!("{}{:.*}{}", self.prefix, dec, value, deg_suffix);
        }
        let auto_prefix = if self.prefix.is_empty() {
            match self.orientation {
                DimOrientation::Radial => "R",
                DimOrientation::Diameter => "Ø",
                _ => "",
            }
        } else {
            self.prefix.as_str()
        };
        let (scaled, dec) = match self.units {
            DimUnits::Millimetres => (value, usize::from(self.decimal_places.min(3))),
            DimUnits::Metres => (value / 1000.0, usize::from(self.decimal_places.clamp(2, 3))),
        };
        format!("{}{:.*}{}", auto_prefix, dec, scaled, self.suffix)
    }
}

/// Frame drawn around a part mark's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkFrame {
    /// Plain text on a leader shelf.
    #[default]
    Underline,
    /// Text enclosed in a rectangular box.
    Box,
    /// Text enclosed in a circular callout.
    Circle,
    /// Text without box or shelf.
    None,
}

impl MarkFrame {
    /// Human-readable label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Underline => "Shelf",
            Self::Box => "Box",
            Self::Circle => "Circle",
            Self::None => "Plain",
        }
    }
}

/// Leader line mode for part marks and associative notes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaderMode {
    /// Always draw a leader line from anchor to text.
    #[default]
    Always,
    /// Place mark near the part without a leader line.
    None,
    /// Place mark centred along the part without a leader.
    InsidePart,
}

impl LeaderMode {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Always => "Leader line",
            Self::None => "No leader",
            Self::InsidePart => "Along part",
        }
    }
}

/// Composable attribute tokens for automatic part marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkElement {
    /// Approved part position (e.g. `B1`, `C1`, `PL1`).
    Position,
    /// Profile designation (e.g. `20Sh1`).
    Profile,
    /// Material grade (e.g. `С255`).
    Material,
    /// Part length in mm.
    Length,
    /// Authored part name (e.g. `К1`, `Б1`).
    Name,
    /// Net mass in kg.
    Mass,
}

impl MarkElement {
    /// All available mark elements in UI display order.
    pub const ALL: [Self; 6] = [
        Self::Position,
        Self::Name,
        Self::Profile,
        Self::Material,
        Self::Length,
        Self::Mass,
    ];

    /// Short display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Position => "Position",
            Self::Name => "Name",
            Self::Profile => "Profile",
            Self::Material => "Material",
            Self::Length => "Length",
            Self::Mass => "Mass",
        }
    }
}

/// View-level automatic part mark rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoMarkSettings {
    /// Whether automatic part marks are drawn on the view.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Ordered list of attributes combined into each mark.
    #[serde(default = "default_mark_elements")]
    pub elements: Vec<MarkElement>,
    /// Frame style around each automatic mark.
    #[serde(default = "default_auto_mark_frame")]
    pub frame: MarkFrame,
    /// Leader line behaviour.
    #[serde(default = "default_auto_leader")]
    pub leader: LeaderMode,
    /// Text height in paper mm.
    #[serde(default = "default_mark_text_h")]
    pub text_height_mm: f64,
}

impl Default for AutoMarkSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            elements: default_mark_elements(),
            frame: MarkFrame::None,
            leader: LeaderMode::None,
            text_height_mm: default_mark_text_h(),
        }
    }
}

/// View-level automatic dimensioning rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoDimSettings {
    /// Auto-dimension grid-to-grid spacings (e.g. `5000`, `4000`).
    #[serde(default)]
    pub grid_dimensions: bool,
    /// Auto-dimension overall horizontal & vertical extents of visible parts.
    #[serde(default)]
    pub overall_dimensions: bool,
    /// Offset distance outside view bounds / grid lines in paper mm.
    #[serde(default = "default_auto_dim_offset")]
    pub offset_mm: f64,
    /// Arrow style for automatic dimensions.
    #[serde(default)]
    pub arrow_style: DimArrowStyle,
}

impl Default for AutoDimSettings {
    fn default() -> Self {
        Self {
            grid_dimensions: false,
            overall_dimensions: false,
            offset_mm: default_auto_dim_offset(),
            arrow_style: DimArrowStyle::Tick,
        }
    }
}

/// Vertical placement of a view's title label relative to its frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewLabelPosition {
    /// Label sits above the view (GOST / Tekla top-label style).
    Top,
    /// Label sits below the view (classic default).
    #[default]
    Bottom,
    /// View label is hidden.
    Hidden,
}

impl ViewLabelPosition {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Top => "Top",
            Self::Bottom => "Bottom",
            Self::Hidden => "Hidden",
        }
    }
}

/// Horizontal alignment of a view's title label relative to its bounding box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewLabelAlign {
    /// Aligned to the left edge of the view.
    Left,
    /// Centred horizontally on the view.
    #[default]
    Center,
    /// Aligned to the right edge of the view.
    Right,
}

impl ViewLabelAlign {
    /// Display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Center => "Center",
            Self::Right => "Right",
        }
    }
}

/// View label / title placement and formatting settings (Level 1 default & Level 2 per-view).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewLabelSettings {
    /// Where the title label sits relative to the view (`Top`, `Bottom`, `Hidden`).
    #[serde(default)]
    pub position: ViewLabelPosition,
    /// Horizontal alignment (`Left`, `Center`, `Right`).
    #[serde(default)]
    pub align: ViewLabelAlign,
    /// Append `1:N` scale suffix after the view title.
    #[serde(default = "default_true")]
    pub show_scale: bool,
    /// Extra vertical offset in paper mm away from the view (`> 0` moves further out).
    #[serde(default)]
    pub offset_mm: f64,
    /// Label text height in paper mm.
    #[serde(default = "default_view_label_h")]
    pub text_height_mm: f64,
}

impl Default for ViewLabelSettings {
    fn default() -> Self {
        Self {
            position: ViewLabelPosition::Bottom,
            align: ViewLabelAlign::Center,
            show_scale: true,
            offset_mm: 0.0,
            text_height_mm: default_view_label_h(),
        }
    }
}

impl ViewLabelSettings {
    /// Formats the view label string from an optional title and scale denominator.
    pub fn format_title(&self, title: Option<&str>, scale_denominator: f64) -> String {
        let trimmed = title.map(str::trim).filter(|s| !s.is_empty());
        match (trimmed, self.show_scale) {
            (Some(t), true) => format!("{t}  1:{scale_denominator}"),
            (Some(t), false) => t.to_owned(),
            (None, true) => format!("1:{scale_denominator}"),
            (None, false) => String::new(),
        }
    }
}

fn default_view_label_h() -> f64 {
    3.4
}

/// View-level properties (display, grids, representation, auto marks, auto dimensions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewDisplaySettings {
    /// Show projected structural grid lines in this view.
    #[serde(default = "default_true")]
    pub show_grids: bool,
    /// Where to draw axis bubbles along grid lines.
    #[serde(default)]
    pub grid_bubbles: GridBubbleMode,
    /// Extension of grid lines beyond the structural bounding box in paper mm.
    #[serde(default = "default_grid_ext")]
    pub grid_extension_mm: f64,
    /// Show member centre lines.
    #[serde(default)]
    pub show_center_lines: bool,
    /// Show bolts and bolt holes.
    #[serde(default = "default_true")]
    pub show_bolts: bool,
    /// Show welds.
    #[serde(default)]
    pub show_welds: bool,
    /// Show hidden lines as dashed (legacy mirror of `lines.hidden_lines` / `own_hidden_lines`).
    #[serde(default)]
    pub show_hidden_lines: bool,
    /// Tekla-style 4-type part line appearance (`Visible`, `Hidden`, `Own hidden`, `Reference`)
    /// plus fillet/radius line visibility.
    #[serde(default)]
    pub lines: PartLinesSettings,
    /// Part geometry representation mode.
    #[serde(default)]
    pub representation: PartRepresentation,
    /// Whether this view's position is locked against `Arrange views`.
    #[serde(default)]
    pub place_fixed: bool,
    /// View label / title placement, alignment, scale display and height.
    #[serde(default)]
    pub label: ViewLabelSettings,
    /// Section forward viewing depth in model mm (Tekla "View depth up"); `None` = unlimited.
    #[serde(default)]
    pub section_depth_forward_mm: Option<f64>,
    /// Section backward depth behind the cut plane in model mm (Tekla "View depth down").
    #[serde(default)]
    pub section_depth_behind_mm: f64,
    /// Automatic part mark settings for this view.
    #[serde(default)]
    pub auto_marks: AutoMarkSettings,
    /// Automatic dimensioning settings for this view.
    #[serde(default)]
    pub auto_dims: AutoDimSettings,
    /// Optional per-view subset of model parts (populated when a filtered 3D Model View is
    /// placed onto a drawing). Empty means the view draws all parts belonging to the drawing.
    #[serde(default, with = "crate::view::identity::list")]
    pub filter_element_ids: Vec<ElementId>,
}

impl Default for ViewDisplaySettings {
    fn default() -> Self {
        Self {
            show_grids: true,
            grid_bubbles: GridBubbleMode::Both,
            grid_extension_mm: default_grid_ext(),
            show_center_lines: false,
            show_bolts: true,
            show_welds: false,
            show_hidden_lines: false,
            lines: PartLinesSettings::default(),
            representation: PartRepresentation::Exact,
            place_fixed: false,
            label: ViewLabelSettings::default(),
            section_depth_forward_mm: None,
            section_depth_behind_mm: 0.0,
            auto_marks: AutoMarkSettings::default(),
            auto_dims: AutoDimSettings::default(),
            filter_element_ids: Vec::new(),
        }
    }
}

/// Drawing lifecycle flags (`31.2`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawingStatusFlags {
    /// Prevent accidental edits/deletion.
    #[serde(default)]
    pub locked: bool,
    /// Keep manual annotations frozen during model updates.
    #[serde(default)]
    pub frozen: bool,
    /// Marked ready for issue.
    #[serde(default)]
    pub ready_for_issue: bool,
    /// Drawing has been formally issued.
    #[serde(default)]
    pub issued: bool,
}

/// One revision entry recorded on the drawing (`31.3`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawingRevision {
    /// Revision mark (e.g. `0`, `1`, `A`, `B`).
    pub mark: String,
    /// Revision date string (e.g. `2026-12-31`).
    pub date: String,
    /// Author / checker initials.
    pub author: String,
    /// Description of the change.
    pub description: String,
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
    /// Leader line visibility mode.
    #[serde(default)]
    pub leader: LeaderMode,
    /// Whether to paint an opaque background mask behind the mark text.
    #[serde(default = "default_true")]
    pub background_opaque: bool,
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
    /// Optional forward viewing depth in model mm (drawn as dashed depth box when selected).
    #[serde(default)]
    pub depth_forward_mm: Option<f64>,
    /// Optional backward depth behind the cut plane in model mm.
    #[serde(default)]
    pub depth_behind_mm: f64,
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
        let char_w = text_h * 0.90;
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
                ((max_chars as f64 * char_w) + 5.5).clamp(13.0, 62.0)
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
    /// Sheet orientation: `true` for landscape (wide, standard for A3/A2/A1/A0), `false` for portrait.
    #[serde(default)]
    pub landscape: bool,
    /// Optional drawing subtitles (`Title 1..3`) and sheet number (`31.1`).
    #[serde(default)]
    pub title_1: String,
    /// Second subtitle line.
    #[serde(default)]
    pub title_2: String,
    /// Third subtitle line.
    #[serde(default)]
    pub title_3: String,
    /// Sheet number label (e.g. `1`, `1/3`).
    #[serde(default = "default_sheet_num")]
    pub sheet_number: String,
    /// Drawing lifecycle flags (Locked, Frozen, Ready for issue, Issued).
    #[serde(default)]
    pub status: DrawingStatusFlags,
    /// Recorded drawing revisions (`31.3`).
    #[serde(default)]
    pub revisions: Vec<DrawingRevision>,
    /// Screen display colour mode (`Color`, `Grayscale`, `Black & white`).
    #[serde(default)]
    pub color_mode: DrawingColorMode,
    /// Whether view boundary frames are visible on screen.
    #[serde(default = "default_true")]
    pub show_view_frames: bool,
    /// Hide the D01 single-member primary dimension (true on GA & Assembly drawings).
    #[serde(default)]
    pub hide_primary_dim: bool,
    /// Optional primary view origin override (allows dragging the primary view on the sheet).
    #[serde(default)]
    pub primary_origin_override: Option<[f64; 2]>,
    /// Optional primary view scale denominator override (`1:N`).
    #[serde(default)]
    pub primary_scale_override: Option<f64>,
    /// Optional primary view projection override (`front`, `top`, `right`).
    #[serde(default)]
    pub primary_plane_override: Option<String>,
    /// Optional primary view title override.
    #[serde(default)]
    pub primary_title_override: Option<String>,
    /// Drawing-level default view settings (inherited by views without per-view overrides).
    #[serde(default)]
    pub default_view_settings: ViewDisplaySettings,
    /// Per-view display, grid, mark and auto-dimensioning overrides keyed by `DrawingViewId`.
    #[serde(default)]
    pub view_settings: BTreeMap<String, ViewDisplaySettings>,
    /// Legacy toggle kept for compatibility with `default_view_settings.auto_marks.enabled`.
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

fn default_dim_text_h() -> f64 {
    2.8
}

fn default_mark_text_h() -> f64 {
    2.8
}

fn default_auto_dim_offset() -> f64 {
    10.0
}

fn default_grid_ext() -> f64 {
    10.0
}

fn default_sheet_num() -> String {
    "1".to_owned()
}

fn default_mark_elements() -> Vec<MarkElement> {
    vec![MarkElement::Position]
}

fn default_auto_mark_frame() -> MarkFrame {
    MarkFrame::None
}

fn default_auto_leader() -> LeaderMode {
    LeaderMode::None
}

impl Default for DrawingExtras {
    fn default() -> Self {
        Self {
            kind: DrawingKind::SinglePart,
            assembly_name: None,
            extra_part_ids: Vec::new(),
            plate_only: false,
            landscape: false,
            title_1: String::new(),
            title_2: String::new(),
            title_3: String::new(),
            sheet_number: default_sheet_num(),
            status: DrawingStatusFlags::default(),
            revisions: Vec::new(),
            color_mode: DrawingColorMode::Color,
            show_view_frames: true,
            hide_primary_dim: false,
            primary_origin_override: None,
            primary_scale_override: None,
            primary_plane_override: None,
            primary_title_override: None,
            default_view_settings: ViewDisplaySettings::default(),
            view_settings: BTreeMap::new(),
            show_auto_marks: true,
            dimensions: Vec::new(),
            marks: Vec::new(),
            section_callouts: Vec::new(),
            tables: Vec::new(),
        }
    }
}

impl DrawingExtras {
    /// Returns `[width_mm, height_mm]` taking `self.landscape` into account.
    pub fn sheet_dimensions_mm(&self, size: Sheet) -> [f64; 2] {
        let [w, h] = size.size_mm();
        if self.landscape {
            [w.max(h), w.min(h)]
        } else {
            [w.min(h), w.max(h)]
        }
    }

    /// Returns effective view display settings for `view_id` (per-view override or drawing default).
    pub fn settings_for_view(&self, view_id: DrawingViewId) -> ViewDisplaySettings {
        self.view_settings
            .get(&view_id.to_string())
            .cloned()
            .unwrap_or_else(|| self.default_view_settings.clone())
    }

    /// Sets per-view display settings for `view_id`.
    pub fn set_view_settings(&mut self, view_id: DrawingViewId, settings: ViewDisplaySettings) {
        self.view_settings.insert(view_id.to_string(), settings);
    }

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
            || self.revisions.len() > MAX_REVISIONS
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

    /// Builds a revision table anchored immediately above the title block when revisions exist.
    pub fn revision_table(&self, sheet_size_mm: [f64; 2], inset_mm: f64) -> Option<DrawingTable> {
        if self.revisions.is_empty() {
            return None;
        }
        let col_widths_mm = vec![14.0, 24.0, 22.0, TITLE_BLOCK_WIDTH_MM - 60.0];
        let rows: Vec<Vec<String>> = self
            .revisions
            .iter()
            .map(|r| {
                vec![
                    r.mark.clone(),
                    r.date.clone(),
                    r.author.clone(),
                    r.description.clone(),
                ]
            })
            .collect();
        let mut table = DrawingTable {
            id: "revision-table".to_owned(),
            title: "REVISIONS".to_owned(),
            source: DrawingTableSource::Custom,
            scope: DrawingTableScope::DrawingElements,
            origin_mm: [0.0, 0.0],
            headers: vec![
                "REV".into(),
                "DATE".into(),
                "BY".into(),
                "DESCRIPTION".into(),
            ],
            col_widths_mm,
            rows,
            totals: None,
            row_height_mm: 5.0,
            header_height_mm: 5.5,
            text_height_mm: 2.2,
            show_title: true,
        };
        let x0 = sheet_size_mm[0] - inset_mm - TITLE_BLOCK_WIDTH_MM;
        let y_top = inset_mm + TITLE_BLOCK_HEIGHT_MM + table.total_height_mm();
        table.origin_mm = [x0, y_top];
        Some(table)
    }

    /// Resolves all interactive dimensions, leader marks, section callout traces, revision
    /// table and inserted tables into deterministic paper-millimetre vector layers for SVG/PDF.
    pub fn to_overlay_layers(
        &self,
        view_frames: &BTreeMap<DrawingViewId, ([f64; 2], f64)>,
        sheet_size_mm: [f64; 2],
        inset_mm: f64,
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
        if let Some(rev) = self.revision_table(sheet_size_mm, inset_mm) {
            layers.push(table_layer(&rev));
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

            strokes.push([a, b]);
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
            match dim.orientation {
                DimOrientation::Angular => {
                    let Some(v_rel) = dim.vertex_rel_mm else {
                        continue;
                    };
                    let v = [origin[0] + v_rel[0], origin[1] + v_rel[1]];
                    let Some(geom) = angular_dim_geometry(v, a, b, dim.offset_mm) else {
                        continue;
                    };
                    strokes.push(witness_segment(a, geom.arc_start));
                    strokes.push(witness_segment(b, geom.arc_end));
                    for pair in geom.arc_points.windows(2) {
                        if let [p0, p1] = pair {
                            strokes.push([*p0, *p1]);
                        }
                    }
                    let label = dim.format_label(geom.angle_deg);
                    let text_h = dim.text_height_mm.clamp(1.6, 8.0);
                    let est_w = label.chars().count() as f64 * text_h * 0.65;
                    if !label.is_empty() {
                        texts.push(SheetOverlayText {
                            text: label,
                            origin_mm: [
                                geom.label_pos[0] - est_w * 0.5,
                                geom.label_pos[1] - text_h * 0.35,
                            ],
                            height_mm: text_h,
                        });
                    }
                    continue;
                }
                DimOrientation::Radial | DimOrientation::Diameter => {
                    let is_diam = dim.orientation == DimOrientation::Diameter;
                    let Some(geom) = radial_dim_geometry(a, b, dim.offset_mm, is_diam, scale)
                    else {
                        continue;
                    };
                    strokes.push([geom.line_start, geom.line_end]);
                    strokes.push([geom.line_end, geom.shelf_end]);
                    push_dim_terminators(&mut strokes, geom.line_start, geom.rim, dim.arrow_style);
                    let label = dim.format_label(geom.model_mm);
                    let text_h = dim.text_height_mm.clamp(1.6, 8.0);
                    if !label.is_empty() {
                        let tx = geom.line_end[0].min(geom.shelf_end[0]) + 1.0;
                        texts.push(SheetOverlayText {
                            text: label,
                            origin_mm: [tx, geom.line_end[1] + 1.0],
                            height_mm: text_h,
                        });
                    }
                    continue;
                }
                _ => {}
            }
            let Some((la, lb, model_mm)) =
                dimension_geometry(a, b, dim.orientation, dim.offset_mm, scale)
            else {
                continue;
            };
            strokes.push(witness_segment(a, la));
            strokes.push(witness_segment(b, lb));
            strokes.push([la, lb]);
            push_dim_terminators(&mut strokes, la, lb, dim.arrow_style);

            let dx = lb[0] - la[0];
            let dy = lb[1] - la[1];
            let len = dx.hypot(dy);
            if len > 0.1 {
                let ux = dx / len;
                let uy = dy / len;
                let nx = -uy;
                let ny = ux;
                let label = dim.format_label(model_mm);
                let text_h = dim.text_height_mm.clamp(1.6, 8.0);
                let mid = [0.5 * (la[0] + lb[0]), 0.5 * (la[1] + lb[1])];
                let est_w = label.chars().count() as f64 * text_h * 0.65;
                let text_origin = if dy.abs() > dx.abs() {
                    // Vertical dimension: place label cleanly beside the line so it never strikes through it.
                    let x = if dim.offset_mm < 0.0 {
                        mid[0] - est_w - 2.2
                    } else {
                        mid[0] + 2.2
                    };
                    [x, mid[1] - text_h * 0.45]
                } else {
                    let offset_n = match dim.text_placement {
                        DimTextPlacement::Above => 1.6,
                        DimTextPlacement::Centered => 0.0,
                    };
                    [
                        mid[0] + nx * offset_n - est_w * 0.5,
                        mid[1] + ny * offset_n - text_h * 0.25,
                    ]
                };
                if !label.is_empty() {
                    texts.push(SheetOverlayText {
                        text: label,
                        origin_mm: text_origin,
                        height_mm: text_h,
                    });
                }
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

            if mark.leader == LeaderMode::Always {
                strokes.push([anchor, pos]);
                let d = 0.7;
                strokes.push([[anchor[0] - d, anchor[1]], [anchor[0], anchor[1] + d]]);
                strokes.push([[anchor[0], anchor[1] + d], [anchor[0] + d, anchor[1]]]);
                strokes.push([[anchor[0] + d, anchor[1]], [anchor[0], anchor[1] - d]]);
                strokes.push([[anchor[0], anchor[1] - d], [anchor[0] - d, anchor[1]]]);
            }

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
                MarkFrame::Circle => {
                    let r = (est_w * 0.5).max(h * 0.9);
                    let cx = pos[0] + dir * r;
                    let cy = pos[1] + h * 0.5;
                    push_circle_strokes(&mut strokes, [cx, cy], r, 24);
                    texts.push(SheetOverlayText {
                        text: mark.text.clone(),
                        origin_mm: [cx - est_w * 0.4, cy - h * 0.4],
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

/// Appends circle outline strokes in paper mm.
pub fn push_circle_strokes(
    strokes: &mut Vec<[[f64; 2]; 2]>,
    center: [f64; 2],
    radius: f64,
    segments: usize,
) {
    let steps = segments.max(8);
    for i in 0..steps {
        let a0 = (i as f64) * std::f64::consts::TAU / (steps as f64);
        let a1 = ((i + 1) as f64) * std::f64::consts::TAU / (steps as f64);
        strokes.push([
            [center[0] + radius * a0.cos(), center[1] + radius * a0.sin()],
            [center[0] + radius * a1.cos(), center[1] + radius * a1.sin()],
        ]);
    }
}

/// Appends terminator strokes (slash tick, pointed arrow, or dot) at `la` and `lb`.
pub fn push_dim_terminators(
    strokes: &mut Vec<[[f64; 2]; 2]>,
    la: [f64; 2],
    lb: [f64; 2],
    style: DimArrowStyle,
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
    match style {
        DimArrowStyle::Tick => {
            let t = 1.6_f64.min(len * 0.35);
            let tx = (ux + nx) * (t * 0.707);
            let ty = (uy + ny) * (t * 0.707);
            for pt in [la, lb] {
                strokes.push([[pt[0] - tx, pt[1] - ty], [pt[0] + tx, pt[1] + ty]]);
            }
        }
        DimArrowStyle::FilledArrow => {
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
        }
        DimArrowStyle::Dot => {
            for pt in [la, lb] {
                push_circle_strokes(strokes, pt, 0.8, 10);
            }
        }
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
        DimOrientation::Angular | DimOrientation::Radial | DimOrientation::Diameter => None,
    }
}

/// Resolved geometry for an angular dimension in paper mm.
#[derive(Debug, Clone)]
pub struct AngularDimGeom {
    /// Sampled arc polyline in paper mm.
    pub arc_points: Vec<[f64; 2]>,
    /// Start point of the arc on ray `vertex -> a`.
    pub arc_start: [f64; 2],
    /// End point of the arc on ray `vertex -> b`.
    pub arc_end: [f64; 2],
    /// Suggested label anchor just outside the arc midpoint.
    pub label_pos: [f64; 2],
    /// Interior angle in degrees `(0..=180)`.
    pub angle_deg: f64,
}

/// Computes resolved paper-mm geometry for an angular dimension centred at `vertex`.
pub fn angular_dim_geometry(
    vertex: [f64; 2],
    a: [f64; 2],
    b: [f64; 2],
    radius_mm: f64,
) -> Option<AngularDimGeom> {
    let ax = a[0] - vertex[0];
    let ay = a[1] - vertex[1];
    let bx = b[0] - vertex[0];
    let by = b[1] - vertex[1];
    if ax.hypot(ay) < 0.1 || bx.hypot(by) < 0.1 {
        return None;
    }
    let ang_a = ay.atan2(ax);
    let ang_b = by.atan2(bx);
    let mut delta = ang_b - ang_a;
    while delta > std::f64::consts::PI {
        delta -= std::f64::consts::TAU;
    }
    while delta < -std::f64::consts::PI {
        delta += std::f64::consts::TAU;
    }
    let angle_deg = delta.abs().to_degrees();
    if !angle_deg.is_finite() || angle_deg < 0.1 {
        return None;
    }
    let r = radius_mm.abs().clamp(4.0, 200.0);
    let steps = 20usize;
    let mut arc_points = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let ang = ang_a + delta * t;
        arc_points.push([vertex[0] + r * ang.cos(), vertex[1] + r * ang.sin()]);
    }
    let arc_start = *arc_points.first()?;
    let arc_end = *arc_points.last()?;
    let mid_ang = ang_a + delta * 0.5;
    let label_pos = [
        vertex[0] + (r + 3.2) * mid_ang.cos(),
        vertex[1] + (r + 3.2) * mid_ang.sin(),
    ];
    Some(AngularDimGeom {
        arc_points,
        arc_start,
        arc_end,
        label_pos,
        angle_deg,
    })
}

/// Resolved geometry for a radial or diameter dimension in paper mm.
#[derive(Debug, Clone, Copy)]
pub struct RadialDimGeom {
    /// Start of the dimension line (centre for radial, opposite rim for diameter).
    pub line_start: [f64; 2],
    /// Point on the circle rim where the arrow/tick lands.
    pub rim: [f64; 2],
    /// End of the inclined leader before the horizontal text shelf.
    pub line_end: [f64; 2],
    /// End of the horizontal text shelf.
    pub shelf_end: [f64; 2],
    /// Model-space radius (or diameter if `is_diameter`) in millimetres.
    pub model_mm: f64,
}

/// Computes resolved paper-mm geometry for a radial (`R`) or diameter (`Ø`) dimension.
pub fn radial_dim_geometry(
    center: [f64; 2],
    rim: [f64; 2],
    offset_mm: f64,
    is_diameter: bool,
    scale_denominator: f64,
) -> Option<RadialDimGeom> {
    let scale = if scale_denominator.is_finite() && scale_denominator > 0.0 {
        scale_denominator
    } else {
        1.0
    };
    let dx = rim[0] - center[0];
    let dy = rim[1] - center[1];
    let r = dx.hypot(dy);
    if !r.is_finite() || r < 0.1 {
        return None;
    }
    let ux = dx / r;
    let uy = dy / r;
    let ext = offset_mm.clamp(3.0, 120.0);
    let line_start = if is_diameter {
        [center[0] - ux * r, center[1] - uy * r]
    } else {
        center
    };
    let line_end = [rim[0] + ux * ext, rim[1] + uy * ext];
    let shelf_dir = if ux >= 0.0 { 1.0 } else { -1.0 };
    let shelf_end = [line_end[0] + shelf_dir * 12.0, line_end[1]];
    let model_mm = if is_diameter {
        2.0 * r * scale
    } else {
        r * scale
    };
    Some(RadialDimGeom {
        line_start,
        rim,
        line_end,
        shelf_end,
        model_mm,
    })
}

/// Computes an extension/witness line segment with gap and overshoot in paper mm.
pub fn witness_segment(anchor: [f64; 2], tip: [f64; 2]) -> [[f64; 2]; 2] {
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
    let mut col_x = x0;
    for w in &table.col_widths_mm {
        col_x += *w;
        if col_x < x0 + width - 0.1 {
            strokes.push([[col_x, grid_top], [col_x, y_bottom]]);
        }
    }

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
    let char_w = (text_h * 0.85).max(0.5);
    let max_chars = (max_width_mm / char_w).floor().max(1.0) as usize;
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else {
        text.chars().take(max_chars).collect()
    }
}
