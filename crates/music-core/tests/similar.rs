use std::time::Duration;

use music_core::queue::{Limits, Queue, Track};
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

fn play(queue: &mut Queue, id: &str) {
    let track = Track {
        recording_mbid: id.into(),
        duration: LENGTH,
    };
    queue.add(1, track, false).unwrap();
    queue.start_next().unwrap();
    assert!(queue.finish().is_none());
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
fn picks_first_tier_with_an_unplayed_match() {
    let index = Index(vec![
        SEED,
        ARTIST,
        Recording {
            group: SEED.group,
            ..Recording::new("same-group")
        },
        Recording {
            genres: SEED.genres,
            ..Recording::new("same-genre")
        },
        Recording {
            tags: SEED.tags,
            ..Recording::new("same-tag")
        },
        Recording::new("unrelated"),
    ]);
    let mut queue = queue();
    let mut rng = StdRng::seed_from_u64(42);
    for expected in ["same-artist", "same-group"] {
        assert_eq!(pick(&index, SEED.id, &queue, &mut rng), Some(expected));
        play(&mut queue, expected);
    }
    let picked = pick(&index, SEED.id, &queue, &mut rng).unwrap();
    let remaining = match picked {
        "same-genre" => "same-tag",
        "same-tag" => "same-genre",
        other => panic!("expected a genre or tag match, got {other}"),
    };
    play(&mut queue, picked);
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), Some(remaining));
    play(&mut queue, remaining);
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), None);
}

#[test]
fn all_recent_until_the_fiftieth_newer_recording() {
    let index = Index(vec![SEED, ARTIST]);
    let mut queue = queue();
    let mut rng = StdRng::seed_from_u64(42);
    play(&mut queue, ARTIST.id);
    play(&mut queue, SEED.id);
    for n in 0..48 {
        play(&mut queue, &format!("other-{n}"));
    }
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), None);
    play(&mut queue, "other-48");
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), Some(ARTIST.id));
}

#[test]
fn empty_catalogue_and_seed_without_metadata_yield_no_pick() {
    let mut rng = StdRng::seed_from_u64(42);
    let queue = queue();
    assert_eq!(pick(&Index(vec![]), SEED.id, &queue, &mut rng), None);
    let index = Index(vec![Recording::new(SEED.id), ARTIST]);
    assert_eq!(pick(&index, SEED.id, &queue, &mut rng), None);
}

#[test]
fn matches_genre_or_tag_when_only_one_is_available() {
    let queue = queue();
    let mut rng = StdRng::seed_from_u64(42);
    for (genres, tags) in [(SEED.genres, &[][..]), (&[][..], SEED.tags)] {
        let seed = Recording {
            genres,
            tags,
            ..Recording::new("seed")
        };
        let index = Index(vec![
            seed,
            Recording {
                id: "match",
                ..seed
            },
        ]);
        assert_eq!(pick(&index, seed.id, &queue, &mut rng), Some("match"));
    }
}

#[test]
fn seeded_ties_ignore_lookup_order_and_duplicate_matches() {
    let other = Recording {
        id: "another-artist-match",
        ..ARTIST
    };
    let ordered = Index(vec![SEED, ARTIST, other]);
    let shuffled = Index(vec![other, SEED, ARTIST, other]);
    let queue = queue();
    for seed in 0..8 {
        let mut rng = StdRng::seed_from_u64(seed);
        let picked = pick(&ordered, SEED.id, &queue, &mut rng).unwrap();
        assert!(picked == ARTIST.id || picked == other.id);
        let mut rng = StdRng::seed_from_u64(seed);
        assert_eq!(Some(picked), pick(&shuffled, SEED.id, &queue, &mut rng));
    }
}
