//! Inert canonical manifest assembly, not an admission or serving boundary.
//!
//! This does not establish a trusted expected set, provenance, request binding,
//! envelope size, authentication, or authority to issue a challenge or watch PASS.

use super::canonical_journeys::{encode_journeys, ManifestJourney};
use super::canonical_routes::{encode_routes, ManifestRoute};
use super::canonical_slots::encode_slots;
use super::manifest_references::manifest_references_are_valid;
use super::ReadSlot;
use sha2::{Digest, Sha256};

/// Inputs for one manifest; callers must establish the expected inputs independently.
#[derive(Clone, Copy)]
pub struct ManifestInputs<'a> {
    pub candidate_sha: &'a str,
    pub slots: &'a [ReadSlot],
    pub routes: &'a [ManifestRoute<'a>],
    pub journeys: &'a [ManifestJourney<'a>],
}

/// Compares separately assembled canonical manifests. A match is not evidence of
/// provenance, completeness, authorization, or a watch PASS. Runtime callers must
/// independently derive and authenticate the candidate-bound expected inputs.
pub fn manifest_matches_expected(
    proposed: &ManifestInputs<'_>,
    expected: Option<&ManifestInputs<'_>>,
) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    let encode = |input: &ManifestInputs<'_>| {
        encode_manifest(
            input.candidate_sha,
            input.slots,
            input.routes,
            input.journeys,
        )
    };
    match (encode(proposed), encode(expected)) {
        (Some(proposed), Some(expected)) => proposed == expected,
        _ => false,
    }
}

/// Hashes an assembled, structurally validated manifest with the v1 domain.
/// This does not establish provenance, expected-set completeness, envelope size,
/// request binding, authentication, authorization, or a watch PASS.
pub fn manifest_digest(
    candidate_sha: &str,
    slots: &[ReadSlot],
    routes: &[ManifestRoute<'_>],
    journeys: &[ManifestJourney<'_>],
) -> Option<String> {
    let manifest = encode_manifest(candidate_sha, slots, routes, journeys)?;
    let mut hash = Sha256::new();
    hash.update(b"two.bot.staging-reads.manifest.v1\n");
    hash.update(manifest.as_bytes());
    Some(hex::encode(hash.finalize()))
}

/// Encodes the fixed-version manifest after representation and structural checks.
/// Callers must independently enforce every trust and admission requirement.
pub fn encode_manifest(
    candidate_sha: &str,
    slots: &[ReadSlot],
    routes: &[ManifestRoute<'_>],
    journeys: &[ManifestJourney<'_>],
) -> Option<String> {
    if candidate_sha.len() != 40
        || !candidate_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !manifest_references_are_valid(routes, journeys)
    {
        return None;
    }
    let slots = encode_slots(slots)?;
    let routes = encode_routes(routes)?;
    let journeys = encode_journeys(journeys)?;
    Some(format!(
        "{{\"v\":\"1\",\"candidate_sha\":\"{candidate_sha}\",\"slots\":{slots},\"routes\":{routes},\"journeys\":{journeys}}}"
    ))
}
