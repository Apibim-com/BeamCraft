// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

use super::{ChangedElement, Failure, Reply, Request, exchange, malformed, unknown_outcome};
use crate::bolt::{
    BoltGroupView, GroupInput, PinnedFastener, bolt_groups, create_bolt_group,
    normalize_group_plane, pinned_fastener, update_bolt_group,
};
use crate::definition::DefinitionRecord;
use crate::library::open_fastener_lookup;
use crate::project::creation::fresh_id;
use beamcraft_host::{control::Control, revision::NoFault};
use beamcraft_model::{ErrorCode, id::ElementId};
use serde::{Deserialize, Serialize};
use session::Refusal;
use std::path::{Path, PathBuf};
use steel::model::command::{CreateBoltGroup, UpdateBoltGroup};

// Preserve the limits of the native fastener and group selectors.
const LIST_LIMIT: usize = 200;

/// One fastener library entry by its exact designation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryFastener {
    /// Local library file.
    pub library: String,
    /// Designation as written in the library.
    pub designation: String,
}

/// Whether to place a group or edit a placed group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoltEdit {
    /// Place a group with a definition from the named library.
    Create(LibraryFastener),
    /// Edit a placed group, optionally replacing its pinned definition.
    Update {
        /// Placed group identity.
        #[serde(with = "crate::view::identity")]
        target: ElementId,
        /// Replacement library entry, when repinning.
        repin: Option<LibraryFastener>,
    },
}

/// The authored change requested by the native bolt bench.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditBoltGroup {
    /// Model store.
    pub store: PathBuf,
    /// Acting profile when supplied by the client.
    pub actor: Option<String>,
    /// Group label.
    pub name: String,
    /// Placement and fastener overrides.
    pub input: GroupInput,
    /// Creation or edit.
    pub edit: BoltEdit,
}

/// Reads the designations offered by a named fastener library.
pub fn list_fasteners_at(
    worker: &Path,
    library: String,
    control: &Control,
) -> Result<Vec<String>, Failure> {
    match exchange(worker, Request::ListFasteners { library }, Some(control))? {
        (Reply::FastenerNames(names), bundle) if bundle.is_empty() => Ok(names),
        _ => Err(malformed()),
    }
}

/// Reads the pinned values of one fastener definition for the preview.
pub fn fastener_at(
    worker: &Path,
    query: LibraryFastener,
    control: &Control,
) -> Result<PinnedFastener, Failure> {
    match exchange(worker, Request::LibraryFastener(query), Some(control))? {
        (Reply::PinnedFastener(fastener), bundle) if bundle.is_empty() => Ok(*fastener),
        _ => Err(malformed()),
    }
}

/// Lists placed bolt groups of the verified head for editing.
pub fn bolt_groups_at(
    worker: &Path,
    store: PathBuf,
    control: &Control,
) -> Result<Vec<BoltGroupView>, Failure> {
    match exchange(worker, Request::ListBoltGroups { store }, Some(control))? {
        (Reply::BoltGroups(groups), bundle) if bundle.is_empty() => Ok(groups),
        _ => Err(malformed()),
    }
}

/// Places or updates a bolt group and its owned holes in one revision.
pub fn edit_bolt_group_at(
    worker: &Path,
    request: EditBoltGroup,
    control: &Control,
) -> Result<ChangedElement, Failure> {
    let target = match request.edit {
        BoltEdit::Create(_) => None,
        BoltEdit::Update { target, .. } => Some(target),
    };
    match exchange(
        worker,
        Request::EditBoltGroup(Box::new(request)),
        Some(control),
    )? {
        (Reply::BoltGroupChanged(change), bundle)
            if target.is_none_or(|id| id == change.id) && bundle.is_empty() =>
        {
            Ok(change)
        }
        _ => Err(unknown_outcome()),
    }
}

pub(super) fn list_fasteners(library: &str) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let lookup = open_fastener_lookup(library)?;
    let names = lookup
        .effective()
        .into_iter()
        .take(LIST_LIMIT)
        .map(|(_, entry)| entry.designation.clone())
        .collect();
    Ok((Reply::FastenerNames(names), Vec::new()))
}

fn library_definition(query: &LibraryFastener) -> Result<DefinitionRecord, Refusal> {
    let lookup = open_fastener_lookup(&query.library)?;
    let (_, entry) = lookup.find(&query.designation)?;
    Ok(entry.record.clone())
}

pub(super) fn read_fastener(query: &LibraryFastener) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let fastener = PinnedFastener::from_record(&library_definition(query)?)?;
    Ok((Reply::PinnedFastener(Box::new(fastener)), Vec::new()))
}

pub(super) fn list_groups(store: &Path) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(store)?;
    let mut groups = bolt_groups(&store)?;
    groups.truncate(LIST_LIMIT);
    Ok((Reply::BoltGroups(groups), Vec::new()))
}

pub(super) fn commit(mut request: EditBoltGroup) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.store)?;
    let context = super::element::mutation_context(request.actor.as_deref())?;
    request.input.plane_normal_mm = normalize_group_plane(request.input.plane_normal_mm)?;
    let (id, change) = match request.edit {
        BoltEdit::Create(query) => {
            let definition = library_definition(&query)?;
            let fastener = PinnedFastener::from_record(&definition)?;
            let id = ElementId::from_uuid(fresh_id()?);
            let command = CreateBoltGroup {
                new_id: id,
                name: request.name,
                inputs: request.input.bind(fastener, None),
            };
            (
                id,
                create_bolt_group(&store, &context, &command, &definition, &mut NoFault)?,
            )
        }
        BoltEdit::Update { target, repin } => {
            let group = bolt_groups(&store)?
                .into_iter()
                .find(|group| group.id == target)
                .ok_or_else(|| {
                    Refusal::new(ErrorCode::NotFound, "no bolt group has this identity")
                })?;
            let definition = match repin {
                Some(query) => library_definition(&query)?,
                None => pinned_fastener(&store, &group.spec)?,
            };
            let fastener = PinnedFastener::from_record(&definition)?;
            let command = UpdateBoltGroup {
                target_id: target,
                name: Some(request.name),
                inputs: request.input.bind(fastener, Some(&group.spec)),
            };
            (
                target,
                update_bolt_group(&store, &context, &command, &definition, &mut NoFault)?,
            )
        }
    };
    Ok((
        Reply::BoltGroupChanged(ChangedElement {
            id,
            revision: (&change.revision).into(),
            replayed: change.replayed,
        }),
        Vec::new(),
    ))
}
