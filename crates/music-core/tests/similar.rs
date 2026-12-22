use std::time::Duration;

use music_core::queue::{Limits, Queue};
use music_core::similar::{pick, CatalogueIndex, Match, Similarity};
use rand::{rngs::StdRng, SeedableRng};

const LENGTH: Duration = Duration::from_secs(60);

fn queue() -> Queue {
    Queue::new(Limits {
        per_member: 3,
        max_track_length: LENGTH,
        fair: false,
    })
}

#[derive(Clone, Copy)]
struct Recording {
    id: &'static str,
    artists: &'static [&'static str],
    group: Option<&'static str>,
    genres: &'static [&'static str],
    tags: &'static [&'static str],
}

impl Recording {
    const fn new(id: &'static str) -> Self {
        Self {
            id,
            artists: &[],
            group: None,
            genres: &[],
            tags: &[],
        }
    }
}

struct Index(Vec<Recording>);

impl CatalogueIndex for Index {
    fn similarity(&self, recording_mbid: &str) -> Option<Similarity<'_>> {
        self.0
            .iter()
            .find(|row| row.id == recording_mbid)
            .map(|row| Similarity {
                artist_mbids: row.artists,
                release_group_mbid: row.group,
                genres: row.genres,
                tags: row.tags,
            })
    }

    fn matching_recordings(&self, query: Match<'_>) -> Vec<&str> {
        self.0
            .iter()
            .filter(|row| match query {
                Match::Artist(artists) => artists.iter().any(|a| row.artists.contains(a)),
                Match::ReleaseGroup(group) => row.group == Some(group),
                Match::GenreOrTag { genres, tags } => {
                    genres.iter().any(|g| row.genres.contains(g))
                        || tags.iter().any(|t| row.tags.contains(t))
                }
            })
            .map(|row| row.id)
            .collect()
    }
}

const SEED: Recording = Recording {
    id: "seed",
    artists: &["artist", "guest"],
    group: Some("group"),
    genres: &["jazz"],
    tags: &["live"],
};
const ARTIST: Recording = Recording {
    artists: &["guest"],
    ..Recording::new("same-artist")
};

#[test]
fn empty_catalogue_and_seed_without_metadata_yield_no_pick() {
    let mut rng = StdRng::seed_from_u64(42);
    let queue = queue();
    assert_eq!(pick(&Index(vec![]), SEED.id, &queue, &mut rng), None);
    let index = Index(vec![Recording::new(SEED.id), ARTIST]);
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), None);
}
