// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

use super::{Failure, Reply, Request, exchange, unknown_outcome};
use crate::project::creation::fresh_id;
use beamcraft_host::{control::Control, revision::NoFault};
use beamcraft_model::id::{ElementId, OpId, ProjectId, RevisionId, WorkspaceId};
use serde::{Deserialize, Serialize};
use session::{Refusal, pipeline::host_uuid};
use std::path::{Path, PathBuf};

pub(super) fn mutation_context(actor: Option<&str>) -> Result<crate::level::LevelContext, Refusal> {
    let actor = match actor {
        Some(actor) => host_uuid(actor)?,
        None => host_uuid(&fresh_id()?.to_string())?,
    };
    Ok(crate::level::LevelContext {
        op_id: OpId::from_uuid(fresh_id()?),
        revision_id: RevisionId::from_uuid(fresh_id()?),
        actor,
        project: ProjectId::from_uuid(fresh_id()?),
        workspace: WorkspaceId::from_uuid(fresh_id()?),
    })
}

/// Deletes one element from its current model.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteElement {
    /// Model store.
    pub store: PathBuf,
    /// Element to remove.
    #[serde(with = "crate::view::identity")]
    pub id: ElementId,
    /// Acting identity when supplied by the client.
    pub actor: Option<String>,
}

/// The result of a model write against a known element.
#[derive(Debug, Serialize, Deserialize)]
pub struct ChangedElement {
    /// Target identity.
    #[serde(with = "crate::view::identity")]
    pub id: ElementId,
    /// Revision holding the change.
    pub revision: crate::catalog::Revision,
    /// Whether an existing operation was replayed.
    pub replayed: bool,
}

/// Deletes an element through the existing model admission and publication pipeline.
pub fn delete_element_at(
    executable: &Path,
    request: DeleteElement,
    control: &Control,
) -> Result<ChangedElement, Failure> {
    let id = request.id;
    match exchange(executable, Request::DeleteElement(request), Some(control))? {
        (Reply::DeletedElement(change), bundle) if change.id == id && bundle.is_empty() => {
            Ok(change)
        }
        _ => Err(unknown_outcome()),
    }
}

pub(super) fn delete(input: &DeleteElement) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&input.store.to_string_lossy())?;
    let context = mutation_context(input.actor.as_deref())?;
    let request = crate::delete::DeleteRequest {
        op_id: context.op_id,
        revision_id: context.revision_id,
        actor: context.actor,
        project: context.project,
        workspace: context.workspace,
        command: beamcraft_model::command::DeleteElement {
            target_id: input.id,
        },
    };
    let change = crate::delete::delete_element(&store, &request, &mut NoFault)?;
    Ok((
        Reply::DeletedElement(ChangedElement {
            id: input.id,
            revision: (&change.revision).into(),
            replayed: change.replayed,
        }),
        Vec::new(),
    ))
}
