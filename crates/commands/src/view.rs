// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Verified store snapshots shared by native clients and view exports.

use crate::plate::{Inspection, inspect};
use beamcraft_host::{revision::RevisionStore, storage::BlobStore};
use session::Refusal;

/// Opens and inspects one store head for display.
pub fn inspect_store(store: &str) -> Result<Inspection, Refusal> {
    if std::fs::metadata(store).is_ok_and(|metadata| !metadata.is_dir()) {
        return Err(Refusal::invalid(
            "the store root is a file and not a store; render an IFC file with --source FILE",
        ));
    }
    let blobs = BlobStore::new(store)
        .map_err(|error| Refusal::new(error.code(), "store root is not usable"))?;
    inspect(&RevisionStore::new(blobs))
}

/// Encodes the displayable geometry of a verified inspection.
pub fn bundle(inspection: &Inspection) -> Result<Vec<u8>, Refusal> {
    if let Some(error) = inspection.reference_view_error {
        return Err(error);
    }
    inspection
        .snapshot
        .to_bundle()
        .map_err(|error| Refusal::new(error.f04_code(), "the view snapshot could not be bundled"))
}
