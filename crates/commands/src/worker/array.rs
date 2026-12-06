// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

use super::{Failure, Reply, Request, exchange, unknown_outcome};
use crate::array::{ArrayRequest, array_elements, array_ids};
use crate::project::creation::fresh_id;
use beamcraft_host::{control::Control, revision::NoFault};
use beamcraft_model::id::ElementId;
use serde::{Deserialize, Serialize};
use session::Refusal;
use std::path::{Path, PathBuf};
use steel::model::command::{ArrayElements, ArrayStep};

#[derive(Serialize, Deserialize)]
#[serde(remote = "ArrayStep")]
enum Step {
    Linear {
        direction: [f64; 3],
        spacing_mm: f64,
    },
    Polar {
        point_mm: [f64; 3],
        axis: [f64; 3],
        angle_rad: f64,
    },
}

/// Creates linear or polar copies of one part as a single revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArrayParts {
    /// Model store.
    pub store: PathBuf,
    /// Acting profile when supplied by the client.
    pub actor: Option<String>,
    /// Part to copy.
    #[serde(with = "crate::view::identity")]
    pub source: ElementId,
    /// Number of copies to make.
    pub count: usize,
    /// Label to use for copies when supplied.
    pub name: Option<String>,
    /// Linear or angular step between neighbouring copies.
    #[serde(with = "Step")]
    pub step: ArrayStep,
}

/// Creates an array of parts in the isolated model worker and returns the number created.
pub fn array_parts_at(
    worker: &Path,
    request: ArrayParts,
    control: &Control,
) -> Result<usize, Failure> {
    let count = request.count;
    match exchange(worker, Request::ArrayParts(request), Some(control))? {
        (Reply::ArrayCreated { copies }, bundle) if copies == count && bundle.is_empty() => {
            Ok(copies)
        }
        _ => Err(unknown_outcome()),
    }
}

pub(super) fn commit(request: ArrayParts) -> Result<(Reply, Vec<u8>), Refusal> {
    steel::layer::install();
    let store = crate::view::open_store(&request.store)?;
    let new_ids = array_ids(request.count, |_| Ok(ElementId::from_uuid(fresh_id()?)))?;
    let context = super::element::mutation_context(request.actor.as_deref())?;
    let command = ArrayElements {
        source_id: request.source,
        name: request.name,
        step: request.step,
        new_ids,
    };
    let change = array_elements(
        &store,
        &ArrayRequest {
            op_id: context.op_id,
            revision_id: context.revision_id,
            actor: context.actor,
            project: context.project,
            workspace: context.workspace,
            command,
        },
        &mut NoFault,
    )?;
    Ok((
        Reply::ArrayCreated {
            copies: change.elements.len(),
        },
        Vec::new(),
    ))
}
