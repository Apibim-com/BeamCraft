// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Typed worker operations for BOM tables and I05 schedules (#847).

use super::{Failure, Reply, Request, exchange, malformed, unknown_outcome};
use crate::assembly::{AssemblyView, assemblies};
use crate::attribute::{AttrContext, AttrModel};
use crate::bom;
use crate::plate::{Inspection, inspect};
use crate::project::creation::fresh_id;
use crate::schedules::{self, StoredSchedule};
use beamcraft_engine::bom::BomRow;
use beamcraft_engine::limits::MAX_ELEMENTS;
use beamcraft_engine::schedule;
use beamcraft_host::control::Control;
use beamcraft_host::revision::{NoFault, RevisionStore};
use beamcraft_model::error::ErrorCode;
use beamcraft_model::id::{ElementId, OpId, ProjectId, RevisionId, WorkspaceId};
use beamcraft_model::schedule::{DefineSchedule, UndefineSchedule};
use serde::{Deserialize, Serialize};
use session::Refusal;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Which report table to evaluate over the verified model revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TablePreset {
    /// Grouped part specification (Mark, Name, Profile, Material, Qty, Length, Mass, Total).
    PartList,
    /// Grouped material summary (Kind, Profile, Material, Qty, Total Length, Area, Mass).
    MaterialSummary,
    /// Assembly schedule (Mark, Name, Main Profile, Parts Qty, Total Mass).
    AssemblyList,
    /// Saved I05 schedule template evaluated by name.
    Schedule {
        /// Stored template name in the USD model.
        name: String,
    },
}

/// Output format for standalone table file export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableExportFormat {
    /// Comma-separated values.
    Csv,
    /// Deterministic HTML document.
    Html,
}

impl TableExportFormat {
    /// File extension token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Html => "html",
        }
    }
}

/// Evaluated report table ready for UI display or insertion onto a drawing sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableData {
    /// Human-readable title of the table.
    pub title: String,
    /// Primary table column headers.
    pub headers: Vec<String>,
    /// Primary table body rows.
    pub rows: Vec<Vec<String>>,
    /// Optional footer totals row aligned with `headers`.
    pub totals: Option<Vec<String>>,
    /// Optional summary/group table column headers (for schedules with `group_by`).
    pub group_headers: Vec<String>,
    /// Optional summary/group table rows.
    pub group_rows: Vec<Vec<String>>,
    /// Revision identity the table was read from.
    pub revision_id: String,
}

/// One stored I05 schedule template summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedScheduleInfo {
    /// Unique template name.
    pub name: String,
    /// Stored version-1 JSON template.
    pub template: String,
}

/// Stored schedules and user attribute names available for building custom schedules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleCatalog {
    /// Defined schedule templates in name order.
    pub schedules: Vec<SavedScheduleInfo>,
    /// Defined I04 user attribute names in schema order.
    pub attributes: Vec<String>,
}

/// Request to evaluate one table over a model store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableQuery {
    /// Model store directory.
    pub store: PathBuf,
    /// Which built-in preset or saved schedule to evaluate.
    pub preset: TablePreset,
    /// Optional subset of element identities (for drawing-scoped tables).
    #[serde(default, with = "optional_ids")]
    pub scope_ids: Option<Vec<ElementId>>,
}

/// Request to export one table to CSV or HTML without replacing an existing file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableExport {
    /// Table query to evaluate.
    pub query: TableQuery,
    /// Output format.
    pub format: TableExportFormat,
    /// Destination file path.
    pub destination: PathBuf,
}

/// Request to define or remove a stored I05 schedule template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleEdit {
    /// Model store directory.
    pub store: PathBuf,
    /// Acting user identity when supplied.
    pub actor: Option<String>,
    /// Template name.
    pub name: String,
    /// When `Some`, defines a new template; when `None`, removes an existing one.
    pub template: Option<String>,
}

mod optional_ids {
    use beamcraft_model::id::ElementId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        ids: &Option<Vec<ElementId>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        ids.as_ref()
            .map(|list| list.iter().map(ToString::to_string).collect::<Vec<_>>())
            .serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Vec<ElementId>>, D::Error> {
        let Some(raw) = Option::<Vec<String>>::deserialize(d)? else {
            return Ok(None);
        };
        raw.into_iter()
            .map(|text| ElementId::parse(&text).map_err(serde::de::Error::custom))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }
}

/// Evaluates a built-in table or saved schedule in the isolated model worker.
pub fn query_table_at(
    worker: &Path,
    query: TableQuery,
    control: &Control,
) -> Result<TableData, Failure> {
    match exchange(worker, Request::QueryTable(query), Some(control))? {
        (Reply::TableData(table), bundle) if bundle.is_empty() => Ok(*table),
        _ => Err(malformed()),
    }
}

/// Lists saved schedule templates and user attributes in the isolated model worker.
pub fn list_schedules_at(
    worker: &Path,
    store: PathBuf,
    control: &Control,
) -> Result<ScheduleCatalog, Failure> {
    match exchange(worker, Request::ListSchedules { store }, Some(control))? {
        (Reply::ScheduleCatalog(catalog), bundle) if bundle.is_empty() => Ok(catalog),
        _ => Err(malformed()),
    }
}

/// Saves or deletes a stored I05 schedule template through the verified commit path.
pub fn edit_schedule_at(
    worker: &Path,
    edit: ScheduleEdit,
    control: &Control,
) -> Result<String, Failure> {
    match exchange(worker, Request::EditSchedule(edit), Some(control))? {
        (Reply::ScheduleEdited(revision_id), bundle) if bundle.is_empty() => Ok(revision_id),
        _ => Err(unknown_outcome()),
    }
}

/// Evaluates and exports a table to CSV or HTML through the isolated model worker.
pub fn export_table_at(
    worker: &Path,
    request: TableExport,
    control: &Control,
) -> Result<usize, Failure> {
    match exchange(worker, Request::ExportTable(request), Some(control))? {
        (Reply::TableExported(bytes), bundle) if bundle.is_empty() => Ok(bytes),
        _ => Err(unknown_outcome()),
    }
}

/// Evaluates a table over an already-inspected revision (shared by the Tables UI and
/// drawing sheet table insertion/refresh).
pub(crate) fn evaluate_table(
    inspection: &Inspection,
    assembly_views: &[AssemblyView],
    attr_model: Option<&AttrModel>,
    stored_schedules: &[StoredSchedule],
    preset: &TablePreset,
    scope_ids: Option<&[ElementId]>,
) -> Result<TableData, Refusal> {
    let mut all_bom = bom::rows(inspection, &inspection.marks)?;
    if let Some(scope) = scope_ids {
        let allowed: BTreeSet<ElementId> = scope.iter().copied().collect();
        all_bom.retain(|row| allowed.contains(&row.id));
    }
    let revision_id = inspection.revision.revision_id.clone();

    match preset {
        TablePreset::PartList => Ok(build_part_list(&all_bom, revision_id)),
        TablePreset::MaterialSummary => build_material_summary(&all_bom, revision_id),
        TablePreset::AssemblyList => Ok(build_assembly_list(
            assembly_views,
            &all_bom,
            scope_ids,
            revision_id,
        )),
        TablePreset::Schedule { name } => {
            let stored = stored_schedules
                .iter()
                .find(|s| s.name == *name)
                .ok_or_else(|| {
                    Refusal::new(ErrorCode::NotFound, "the schedule template is not defined")
                })?;
            let model = attr_model.ok_or_else(|| {
                Refusal::new(
                    ErrorCode::BackendUnavailable,
                    "attribute state is unavailable for schedule evaluation",
                )
            })?;
            let json = schedules::decode(stored.template.as_bytes())?;
            let (template, specs, _) = schedules::template(&json, model)?;
            let filter = match json.get("filter") {
                Ok(rule) => {
                    let rule = schedules::decode_rule(rule, &template.columns)?;
                    rule.admit(&template).map_err(Refusal::from)?;
                    Some((template.clone(), rule))
                }
                Err(_) => None,
            };
            let input_rows = schedules::rows(&all_bom, model, filter.as_ref(), &specs)?;
            let built = schedule::build(&template, &input_rows, MAX_ELEMENTS)?;
            let headers = template.columns.iter().map(|c| c.label.clone()).collect();
            let (group_headers, group_rows) = schedule_groups(&template, &built);
            Ok(TableData {
                title: name.clone(),
                headers,
                rows: built.rows,
                totals: None,
                group_headers,
                group_rows,
                revision_id,
            })
        }
    }
}

fn short_mark(row: &BomRow) -> String {
    let id_text = row.id.to_string();
    if row.mark == id_text {
        "—".to_owned()
    } else {
        row.mark.clone()
    }
}

fn build_part_list(bom_rows: &[BomRow], revision_id: String) -> TableData {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct GroupKey {
        mark: String,
        profile: String,
        material: String,
        length_tenths: i64,
        name: String,
    }
    struct Acc {
        mark: String,
        name: String,
        profile: String,
        material: String,
        length_mm: Option<f64>,
        qty: u64,
        unit_mass: Option<f64>,
        total_mass: f64,
        all_mass_known: bool,
    }
    let mut grouped: BTreeMap<GroupKey, Acc> = BTreeMap::new();
    for row in bom_rows {
        let mark = short_mark(row);
        let length_tenths = row.length_mm.map_or(-1, |len| (len * 10.0).round() as i64);
        let key = GroupKey {
            mark: mark.clone(),
            profile: row.profile.clone(),
            material: row.material.clone(),
            length_tenths,
            name: row.name.clone(),
        };
        let entry = grouped.entry(key).or_insert_with(|| Acc {
            mark,
            name: row.name.clone(),
            profile: row.profile.clone(),
            material: row.material.clone(),
            length_mm: row.length_mm,
            qty: 0,
            unit_mass: row.mass_kg,
            total_mass: 0.0,
            all_mass_known: true,
        });
        entry.qty = entry.qty.saturating_add(1);
        match row.mass_kg {
            Some(mass) => entry.total_mass += mass,
            None => entry.all_mass_known = false,
        }
    }

    let mut items: Vec<Acc> = grouped.into_values().collect();
    items.sort_by(|a, b| {
        natural_cmp(&a.mark, &b.mark)
            .then_with(|| natural_cmp(&a.profile, &b.profile))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut total_qty = 0u64;
    let mut total_mass = 0.0f64;
    let mut any_mass = false;
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        total_qty = total_qty.saturating_add(item.qty);
        if item.all_mass_known && item.unit_mass.is_some() {
            total_mass += item.total_mass;
            any_mass = true;
        }
        rows.push(vec![
            item.mark,
            item.name,
            item.profile,
            item.material,
            item.qty.to_string(),
            item.length_mm
                .map_or_else(String::new, |l| format!("{l:.0}")),
            item.unit_mass
                .map_or_else(String::new, |m| format!("{m:.2}")),
            if item.all_mass_known && item.unit_mass.is_some() {
                format!("{:.2}", item.total_mass)
            } else {
                String::new()
            },
        ]);
    }
    let totals = Some(vec![
        "TOTAL".to_owned(),
        String::new(),
        String::new(),
        String::new(),
        total_qty.to_string(),
        String::new(),
        String::new(),
        if any_mass {
            format!("{total_mass:.2}")
        } else {
            String::new()
        },
    ]);
    TableData {
        title: "PART LIST".to_owned(),
        headers: vec![
            "POS".into(),
            "NAME".into(),
            "PROFILE".into(),
            "MATERIAL".into(),
            "QTY".into(),
            "LENGTH MM".into(),
            "UNIT KG".into(),
            "TOTAL KG".into(),
        ],
        rows,
        totals,
        group_headers: Vec::new(),
        group_rows: Vec::new(),
        revision_id,
    }
}

fn build_material_summary(bom_rows: &[BomRow], revision_id: String) -> Result<TableData, Refusal> {
    let report = beamcraft_engine::bom::tables(bom_rows, MAX_ELEMENTS)?;
    let mut total_qty = 0u64;
    let mut total_len_m = 0.0f64;
    let mut total_area = 0.0f64;
    let mut total_mass = 0.0f64;
    let mut any_mass = false;
    let mut rows = Vec::with_capacity(report.groups.len());
    for group in &report.groups {
        total_qty = total_qty.saturating_add(group.count);
        let len_m = group.total_length_mm.map(|mm| mm / 1000.0);
        if let Some(m) = len_m {
            total_len_m += m;
        }
        total_area += group.total_area_m2;
        if let Some(mass) = group.total_mass_kg {
            total_mass += mass;
            any_mass = true;
        }
        rows.push(vec![
            group.kind.to_ascii_uppercase(),
            group.profile.clone(),
            group.material.clone(),
            group.count.to_string(),
            len_m.map_or_else(String::new, |m| format!("{m:.2}")),
            format!("{:.2}", group.total_area_m2),
            group
                .total_mass_kg
                .map_or_else(String::new, |m| format!("{m:.2}")),
        ]);
    }
    let totals = Some(vec![
        "TOTAL".to_owned(),
        String::new(),
        String::new(),
        total_qty.to_string(),
        format!("{total_len_m:.2}"),
        format!("{total_area:.2}"),
        if any_mass {
            format!("{total_mass:.2}")
        } else {
            String::new()
        },
    ]);
    Ok(TableData {
        title: "MATERIAL SUMMARY".to_owned(),
        headers: vec![
            "KIND".into(),
            "PROFILE".into(),
            "MATERIAL".into(),
            "QTY".into(),
            "LENGTH M".into(),
            "AREA M2".into(),
            "MASS KG".into(),
        ],
        rows,
        totals,
        group_headers: Vec::new(),
        group_rows: Vec::new(),
        revision_id,
    })
}

fn build_assembly_list(
    assembly_views: &[AssemblyView],
    bom_rows: &[BomRow],
    scope_ids: Option<&[ElementId]>,
    revision_id: String,
) -> TableData {
    let by_part: BTreeMap<ElementId, &BomRow> = bom_rows.iter().map(|r| (r.id, r)).collect();
    let scope_set: Option<BTreeSet<ElementId>> = scope_ids.map(|ids| ids.iter().copied().collect());
    let mut rows = Vec::new();
    let mut total_parts = 0usize;
    let mut total_mass = 0.0f64;
    let mut any_mass = false;

    let mut sorted: Vec<&AssemblyView> = assembly_views.iter().collect();
    sorted.sort_by(|a, b| {
        let ma = a.mark.as_deref().unwrap_or("");
        let mb = b.mark.as_deref().unwrap_or("");
        natural_cmp(ma, mb).then_with(|| a.name.cmp(&b.name))
    });

    for asm in sorted {
        if let Some(scope) = &scope_set
            && !asm.parts.iter().any(|p| scope.contains(p))
            && !asm.main.is_some_and(|m| scope.contains(&m))
        {
            continue;
        }
        let main_profile = asm
            .main
            .and_then(|id| by_part.get(&id))
            .map(|r| r.profile.clone())
            .unwrap_or_default();
        let mut mass_sum = 0.0f64;
        let mut has_mass = false;
        let mut part_count = 0usize;
        let mut seen = BTreeSet::new();
        for part_id in asm.main.iter().chain(asm.parts.iter()) {
            if !seen.insert(*part_id) {
                continue;
            }
            if let Some(row) = by_part.get(part_id) {
                part_count += 1;
                if let Some(m) = row.mass_kg {
                    mass_sum += m;
                    has_mass = true;
                }
            }
        }
        total_parts = total_parts.saturating_add(part_count);
        if has_mass {
            total_mass += mass_sum;
            any_mass = true;
        }
        rows.push(vec![
            asm.mark.clone().unwrap_or_else(|| "—".to_owned()),
            asm.name.clone(),
            main_profile,
            part_count.to_string(),
            if has_mass {
                format!("{mass_sum:.2}")
            } else {
                String::new()
            },
        ]);
    }
    let totals = Some(vec![
        "TOTAL".to_owned(),
        format!("{} ASM", rows.len()),
        String::new(),
        total_parts.to_string(),
        if any_mass {
            format!("{total_mass:.2}")
        } else {
            String::new()
        },
    ]);
    TableData {
        title: "ASSEMBLY LIST".to_owned(),
        headers: vec![
            "MARK".into(),
            "NAME".into(),
            "MAIN PROFILE".into(),
            "PARTS".into(),
            "MASS KG".into(),
        ],
        rows,
        totals,
        group_headers: Vec::new(),
        group_rows: Vec::new(),
        revision_id,
    }
}

fn schedule_groups(
    template: &schedule::Template,
    built: &schedule::Schedule,
) -> (Vec<String>, Vec<Vec<String>>) {
    if template.group_by.is_empty() && !template.columns.iter().any(|c| c.total) {
        return (Vec::new(), Vec::new());
    }
    let mut headers: Vec<String> = template
        .group_by
        .iter()
        .filter_map(|i| template.columns.get(*i).map(|c| c.label.clone()))
        .collect();
    headers.push("count".to_owned());
    let totalled: Vec<usize> = template
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.total)
        .map(|(i, _)| i)
        .collect();
    for i in &totalled {
        if let Some(col) = template.columns.get(*i) {
            headers.push(col.label.clone());
        }
    }
    let rows = built
        .groups
        .iter()
        .map(|g| {
            let mut cells = g.cells.clone();
            cells.push(g.count.to_string());
            for total in &g.totals {
                let text = match &total.sum {
                    Some(schedule::CellValue::Number(v)) => format!("{v:.2}"),
                    Some(schedule::CellValue::Integer(v)) => v.to_string(),
                    _ => String::new(),
                };
                cells.push(text);
            }
            cells
        })
        .collect();
    (headers, rows)
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ac), Some(bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut an = 0u64;
                while let Some(&c) = ai.peek() {
                    if let Some(d) = c.to_digit(10) {
                        an = an.saturating_mul(10).saturating_add(u64::from(d));
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut bn = 0u64;
                while let Some(&c) = bi.peek() {
                    if let Some(d) = c.to_digit(10) {
                        bn = bn.saturating_mul(10).saturating_add(u64::from(d));
                        bi.next();
                    } else {
                        break;
                    }
                }
                let ord = an.cmp(&bn);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            _ => {
                let ord = ai.next().cmp(&bi.next());
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn csv_cell(text: &str, out: &mut String) {
    if text.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for ch in text.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(text);
    }
}

fn render_csv(table: &TableData) -> String {
    let mut out = String::new();
    for (i, label) in table.headers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        csv_cell(label, &mut out);
    }
    out.push('\n');
    for row in table.rows.iter().chain(table.totals.iter()) {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            csv_cell(cell, &mut out);
        }
        out.push('\n');
    }
    out
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_html(table: &TableData) -> String {
    let mut out = format!(
        "<!doctype html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:sans-serif;margin:24px}}table{{border-collapse:collapse;width:100%}}\
         th,td{{border:1px solid #333;padding:6px 10px;text-align:left}}th{{background:#eee}}\
         tr.total td{{font-weight:bold;background:#f7f7f7}}</style>\n</head>\n<body>\n<h1>{}</h1>\n<table>\n<tr>",
        escape_html(&table.title),
        escape_html(&table.title),
    );
    for h in &table.headers {
        out.push_str(&format!("<th>{}</th>", escape_html(h)));
    }
    out.push_str("</tr>\n");
    for row in &table.rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str(&format!("<td>{}</td>", escape_html(cell)));
        }
        out.push_str("</tr>\n");
    }
    if let Some(totals) = &table.totals {
        out.push_str("<tr class=\"total\">");
        for cell in totals {
            out.push_str(&format!("<td>{}</td>", escape_html(cell)));
        }
        out.push_str("</tr>\n");
    }
    out.push_str("</table>\n</body>\n</html>\n");
    out
}

fn attr_context(store: &RevisionStore, actor: Option<&str>) -> Result<AttrContext, Refusal> {
    let actor = match actor {
        Some(text) => beamcraft_host::revision::Uuid7::parse(text)
            .map_err(|_| Refusal::new(ErrorCode::InvalidArgument, "actor id must be UUIDv7"))?,
        None => beamcraft_host::revision::Uuid7::parse(&fresh_id()?.to_string())
            .map_err(|_| Refusal::new(ErrorCode::IntegrityError, "fresh actor id was invalid"))?,
    };
    let (project, workspace) = match store.open() {
        Ok(rev) => {
            let content = rev.manifest().content();
            (
                ProjectId::parse(content.project().as_str())
                    .map_err(|_| Refusal::new(ErrorCode::IntegrityError, "invalid project id"))?,
                WorkspaceId::parse(content.workspace().as_str())
                    .map_err(|_| Refusal::new(ErrorCode::IntegrityError, "invalid workspace id"))?,
            )
        }
        Err(_) => (
            ProjectId::from_uuid(fresh_id()?),
            WorkspaceId::from_uuid(fresh_id()?),
        ),
    };
    Ok(AttrContext {
        op_id: OpId::from_uuid(fresh_id()?),
        revision_id: RevisionId::from_uuid(fresh_id()?),
        actor,
        project,
        workspace,
    })
}

pub(super) fn query(request: &TableQuery) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.store)?;
    let inspection = inspect(&store)?;
    let assembly_views = assemblies(&store)?;
    let (attr_model, _) = schedules::pinned(&store)?;
    let stored_schedules = schedules::stored(&store)?;
    let data = evaluate_table(
        &inspection,
        &assembly_views,
        Some(&attr_model),
        &stored_schedules,
        &request.preset,
        request.scope_ids.as_deref(),
    )?;
    Ok((Reply::TableData(Box::new(data)), Vec::new()))
}

pub(super) fn list_schedules(store_path: &Path) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(store_path)?;
    let stored = schedules::stored(&store)?;
    let attributes = match schedules::pinned(&store) {
        Ok((model, _)) => model.schema.iter().map(|def| def.name.clone()).collect(),
        Err(_) => Vec::new(),
    };
    let catalog = ScheduleCatalog {
        schedules: stored
            .into_iter()
            .map(|s| SavedScheduleInfo {
                name: s.name,
                template: s.template,
            })
            .collect(),
        attributes,
    };
    Ok((Reply::ScheduleCatalog(catalog), Vec::new()))
}

pub(super) fn edit_schedule(request: &ScheduleEdit) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.store)?;
    let context = attr_context(&store, request.actor.as_deref())?;
    let change = match &request.template {
        Some(template) => schedules::define_schedule(
            &store,
            &context,
            &DefineSchedule {
                name: request.name.clone(),
                template: template.clone(),
            },
            &mut NoFault,
        )?,
        None => schedules::undefine_schedule(
            &store,
            &context,
            &UndefineSchedule {
                name: request.name.clone(),
            },
            &mut NoFault,
        )?,
    };
    Ok((
        Reply::ScheduleEdited(change.revision.revision_id),
        Vec::new(),
    ))
}

pub(super) fn export(request: &TableExport) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.query.store)?;
    let inspection = inspect(&store)?;
    let assembly_views = assemblies(&store)?;
    let (attr_model, _) = schedules::pinned(&store)?;
    let stored_schedules = schedules::stored(&store)?;
    let data = evaluate_table(
        &inspection,
        &assembly_views,
        Some(&attr_model),
        &stored_schedules,
        &request.query.preset,
        request.query.scope_ids.as_deref(),
    )?;
    let text = match request.format {
        TableExportFormat::Csv => render_csv(&data),
        TableExportFormat::Html => render_html(&data),
    };
    let bytes = text.as_bytes();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&request.destination)
        .map_err(|_| {
            Refusal::new(
                ErrorCode::InvalidArgument,
                "table export destination cannot be written",
            )
        })?;
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        return Err(Refusal::new(
            ErrorCode::BackendUnavailable,
            "table export could not be written",
        ));
    }
    Ok((Reply::TableExported(bytes.len()), Vec::new()))
}
