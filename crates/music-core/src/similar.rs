//! Select a similar recording from the local catalogue for autoplay.

use rand::seq::IndexedRandom;

use crate::queue::Queue;

/// Metadata for the last played recording. Empty slices and `None` represent
/// fields absent from the catalogue. The index supplies normalized genres and tags.
pub struct Similarity<'a> {
    pub artist_mbids: &'a [&'a str],
    pub release_group_mbid: Option<&'a str>,
    pub genres: &'a [&'a str],
    pub tags: &'a [&'a str],
}

/// Match any credited artist, a release group, or any shared genre or tag.
pub enum Match<'a> {
    Artist(&'a [&'a str]),
    ReleaseGroup(&'a str),
    GenreOrTag {
        genres: &'a [&'a str],
        tags: &'a [&'a str],
    },
}

pub trait CatalogueIndex {
    fn similarity(&self, recording_mbid: &str) -> Option<Similarity<'_>>;

    /// Return matching recording MBIDs from the local index in any order.
    /// A recording can appear more than once if it matches multiple keys.
    fn matching_recordings(&self, query: Match<'_>) -> Vec<&str>;
}

/// Pick from the first tier with eligible recordings, in artist, release group,
/// then genre or tag order. The seed and the queue's last 50 distinct recordings
/// are excluded. Identical RNG state and index contents yield the same pick.
pub fn pick<'a>(
    index: &'a impl CatalogueIndex,
    seed_mbid: &str,
    queue: &Queue,
    rng: &mut impl rand::Rng,
) -> Option<&'a str> {
    let seed = index.similarity(seed_mbid)?;
    let tiers = [
        (!seed.artist_mbids.is_empty()).then_some(Match::Artist(seed.artist_mbids)),
        seed.release_group_mbid.map(Match::ReleaseGroup),
        (!seed.genres.is_empty() || !seed.tags.is_empty()).then_some(Match::GenreOrTag {
            genres: seed.genres,
            tags: seed.tags,
        }),
    ];
    tiers.into_iter().flatten().find_map(|query| {
        let mut candidates = index.matching_recordings(query);
        candidates.retain(|&id| id != seed_mbid && !queue.recently_played(id));
        candidates.sort_unstable();
        candidates.dedup();
        candidates.choose(rng).copied()
    })
}
