// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Apibim

//! Typed client and private pipe protocol for isolated application operations.

use crate::ifc_view::{Facts, ForeignBody};
use beamcraft_engine::query::bundle::max_bundle_bytes;
use beamcraft_engine::{ElementId, Limits, ViewSnapshot};
use beamcraft_host::control::{Control, HostError};
use beamcraft_host::worker;
use beamcraft_model::ErrorCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;

const MAGIC: [u8; 8] = *b"BCWORK02";
const MAX_REQUEST: usize = 32 * 1024;
const MAX_REPLY_METADATA: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
enum Request {
    StoreView {
        store: String,
        include_guides: bool,
    },
    ForeignView {
        source: String,
        include_bodies: bool,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    StoreView {
        facts: StoreViewFacts,
        guides: Option<crate::view::ViewGuides>,
    },
    ForeignView {
        facts: Facts,
        bodies: Vec<(usize, ForeignBody)>,
    },
    Refusal {
        code: String,
        message: String,
        rule_id: Option<String>,
    },
}

/// A refusal from the operation or from its isolated execution.
#[derive(Debug)]
pub struct Failure {
    /// Stable operation code.
    pub code: ErrorCode,
    /// Safe diagnostic text.
    pub message: String,
    /// A domain rule associated with the refusal, when available.
    pub rule_id: Option<String>,
}

impl From<HostError> for Failure {
    fn from(error: HostError) -> Self {
        Self {
            code: error.code,
            rule_id: None,
            message: if error.deadline {
                "the model worker did not finish in time"
            } else {
                error.message()
            }
            .to_owned(),
        }
    }
}

fn malformed() -> Failure {
    Failure {
        code: ErrorCode::BackendUnavailable,
        rule_id: None,
        message: "the model worker returned an unreadable reply".to_owned(),
    }
}

/// A read-only IFC view and the facts from the same read.
#[derive(Debug)]
pub struct ForeignView {
    /// Engine bundle bytes, also used by the CLI's binary output.
    pub bundle: Vec<u8>,
    /// Source and snapshot summary.
    pub facts: Facts,
    /// Facts keyed by synthetic element identity, when requested.
    pub bodies: BTreeMap<ElementId, ForeignBody>,
}

/// Builds the IFC view in the installed worker, under the caller's control and display limits.
pub fn foreign_view(
    source: &str,
    include_bodies: bool,
    control: Option<&Control>,
) -> Result<ForeignView, Failure> {
    foreign_view_at(&worker::sibling_worker()?, source, include_bodies, control)
}

/// Builds an IFC view with the worker from a specific installation.
pub fn foreign_view_at(
    executable: &Path,
    source: &str,
    include_bodies: bool,
    control: Option<&Control>,
) -> Result<ForeignView, Failure> {
    if source.len() > MAX_REQUEST {
        return Err(request_limit());
    }
    let (reply, bundle) = exchange(
        executable,
        Request::ForeignView {
            source: source.to_owned(),
            include_bodies,
        },
        control,
    )?;
    let Reply::ForeignView { facts, bodies } = reply else {
        return Err(malformed());
    };
    if facts.bundle_bytes != bundle.len() {
        return Err(malformed());
    }
    let digest = facts
        .digest
        .parse::<beamcraft_model::digest::ContentDigest>()
        .map_err(|_| malformed())?;
    let mut by_id = BTreeMap::new();
    for (ordinal, body) in bodies {
        let id = beamcraft_engine::scene::foreign_display_id(digest.as_bytes(), ordinal)
            .ok_or_else(malformed)?;
        if by_id.insert(id, body).is_some() {
            return Err(malformed());
        }
    }
    if include_bodies && by_id.len() != facts.elements {
        return Err(malformed());
    }
    Ok(ForeignView {
        bundle,
        facts,
        bodies: by_id,
    })
}

fn request_limit() -> Failure {
    Failure {
        code: ErrorCode::LimitExceeded,
        rule_id: None,
        message: "the worker request exceeds its size limit".into(),
    }
}

fn exchange(
    executable: &Path,
    request: Request,
    control: Option<&Control>,
) -> Result<(Reply, Vec<u8>), Failure> {
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, &request).map_err(|_| malformed())?;
    if bytes.len() > MAX_REQUEST {
        return Err(request_limit());
    }
    let bundle_limit = max_bundle_bytes(&Limits::MAXIMA);
    let mut response = worker::read(
        executable,
        bytes,
        MAGIC.len() + 4 + MAX_REPLY_METADATA + bundle_limit,
        control,
    )?;
    let mut input = response.strip_prefix(&MAGIC).ok_or_else(malformed)?;
    let mut length = [0; 4];
    input.read_exact(&mut length).map_err(|_| malformed())?;
    let length = usize::try_from(u32::from_le_bytes(length)).map_err(|_| malformed())?;
    if length > MAX_REPLY_METADATA {
        return Err(malformed());
    }
    let (metadata, bundle) = input.split_at_checked(length).ok_or_else(malformed)?;
    let reply = serde_json::from_slice::<Reply>(metadata).map_err(|_| malformed())?;
    if let Reply::Refusal {
        code,
        message,
        rule_id,
    } = reply
    {
        if !bundle.is_empty() || message.len() > 1024 {
            return Err(malformed());
        }
        return Err(Failure {
            code: ErrorCode::parse(&code).ok_or_else(malformed)?,
            message,
            rule_id,
        });
    }
    if bundle.len() > bundle_limit {
        return Err(malformed());
    }
    let offset = response.len().saturating_sub(bundle.len());
    response.drain(..offset);
    Ok((reply, response))
}

/// Facts of the verified head that supplied a store snapshot.
#[derive(Debug, Serialize, Deserialize)]
pub struct StoreViewFacts {
    /// Revision identity.
    pub revision_id: String,
    /// Snapshot token.
    pub token: String,
    /// Number of displayed elements.
    pub elements: usize,
    /// Number of distinct meshes.
    pub meshes: usize,
    /// Authored plates without supported geometry.
    pub skipped_plates: Vec<String>,
}

/// The bundle and facts of one verified store head.
#[derive(Debug)]
pub struct StoreView {
    /// Engine bundle tracing back to the verified revision.
    pub bundle: Vec<u8>,
    /// Summary of the revision and snapshot.
    pub facts: StoreViewFacts,
    /// Optional native viewport guides from the same inspection.
    pub guides: Option<crate::view::ViewGuides>,
}

/// Loads a verified store snapshot in the installed worker.
pub fn store_view(store: &str, control: Option<&Control>) -> Result<StoreView, Failure> {
    store_view_at(&worker::sibling_worker()?, store, false, control)
}

/// Reads a store from a specific worker installation, optionally including viewport guides.
pub fn store_view_at(
    executable: &Path,
    store: &str,
    include_guides: bool,
    control: Option<&Control>,
) -> Result<StoreView, Failure> {
    if store.len() > MAX_REQUEST {
        return Err(request_limit());
    }
    let (reply, bundle) = exchange(
        executable,
        Request::StoreView {
            store: store.to_owned(),
            include_guides,
        },
        control,
    )?;
    let Reply::StoreView { facts, guides } = reply else {
        return Err(malformed());
    };
    Ok(StoreView {
        bundle,
        facts,
        guides,
    })
}

fn build_store_view(
    store: &str,
    include_guides: bool,
) -> Result<(Reply, Vec<u8>), session::Refusal> {
    steel::layer::install();
    let inspection = crate::view::inspect_store(store)?;
    let bundle = crate::view::bundle(&inspection)?;
    let facts = StoreViewFacts {
        revision_id: inspection.revision.revision_id.clone(),
        token: inspection.snapshot.token().as_str().to_owned(),
        elements: inspection.snapshot.len(),
        meshes: inspection.snapshot.meshes().len(),
        skipped_plates: inspection
            .unsupported_plates
            .iter()
            .map(|plate| plate.authored.id.to_string())
            .collect(),
    };
    let guides = include_guides
        .then(|| crate::view::guides(&inspection))
        .transpose()?;
    Ok((Reply::StoreView { facts, guides }, bundle))
}

impl ForeignView {
    /// Reopens and verifies the bundle and its association with the source facts.
    pub fn snapshot(&self, limits: &Limits) -> Result<ViewSnapshot, Failure> {
        let snapshot =
            ViewSnapshot::from_bundle(&self.bundle, limits).map_err(|error| Failure {
                code: error.f04_code(),
                rule_id: None,
                message: "the view snapshot was refused".to_owned(),
            })?;
        if snapshot.pin().revision().to_string() != self.facts.digest
            || snapshot.token().as_str() != self.facts.token
            || (!self.bodies.is_empty()
                && (self.bodies.len() != snapshot.len()
                    || snapshot
                        .elements()
                        .iter()
                        .any(|element| !self.bodies.contains_key(&element.id))))
        {
            return Err(malformed());
        }
        Ok(snapshot)
    }
}

/// Serves one private pipe request. The parent supervises the lifetime of the process.
pub fn serve(input: impl Read, mut output: impl Write) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut bytes = Vec::new();
    input
        .take((MAX_REQUEST + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REQUEST {
        return Err(invalid());
    }
    let request = bytes.strip_prefix(&MAGIC).ok_or_else(invalid)?;
    let request = serde_json::from_slice(request).map_err(|_| invalid())?;
    let result = match request {
        Request::StoreView {
            store,
            include_guides,
        } => build_store_view(&store, include_guides),
        Request::ForeignView {
            source,
            include_bodies,
        } => crate::ifc_view::bundle(&source).map(|(bundle, facts, bodies)| {
            (
                Reply::ForeignView {
                    facts,
                    bodies: if include_bodies { bodies } else { Vec::new() },
                },
                bundle,
            )
        }),
    };
    let (reply, bundle) = result.unwrap_or_else(|error| {
        (
            Reply::Refusal {
                code: error.code.as_str().to_owned(),
                message: error.message.to_owned(),
                rule_id: error.rule_id.map(str::to_owned),
            },
            Vec::new(),
        )
    });
    let metadata = serde_json::to_vec(&reply).map_err(|_| invalid())?;
    if metadata.len() > MAX_REPLY_METADATA {
        return Err(invalid());
    }
    let length = u32::try_from(metadata.len()).map_err(|_| invalid())?;
    output.write_all(&MAGIC)?;
    output.write_all(&length.to_le_bytes())?;
    output.write_all(&metadata)?;
    output.write_all(&bundle)?;
    output.flush()
}
