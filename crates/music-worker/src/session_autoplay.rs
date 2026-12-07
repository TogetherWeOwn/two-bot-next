use std::collections::{HashMap, HashSet};

use chacha20poly1305::aead::rand_core::{OsRng, RngCore};
use music_core::autoplay::{candidates, Favorite};
use music_core::similar::{self, CatalogueIndex, Match, Similarity};
use serde::de::DeserializeOwned;

use super::*;

const TURN: Duration = Duration::from_secs(5);

pub(super) struct Autoplay {
    pub http: reqwest::Client,
    pub epoch: HeaderValue,
    pub guild: u64,
    pub endpoint: String,
}

#[derive(Deserialize)]
struct Candidate {
    user_id: String,
    recording_mbid: String,
    candidate_version: String,
}

#[derive(Deserialize)]
struct Lookup {
    switch_revision: u64,
    favorites: Option<Vec<Candidate>>,
    similar: Option<Similar>,
}

/// The seed's optional similarity keys and the recordings that share each. A Worker that
/// predates a field omits it, and a catalogue without the data leaves it empty or null.
#[derive(Deserialize)]
struct Similar {
    artist_mbid: Option<String>,
    #[serde(default)]
    recordings: Vec<String>,
    #[serde(default)]
    release_group_mbid: Option<String>,
    #[serde(default)]
    release_group_recordings: Vec<String>,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    label_recordings: Vec<String>,
}

struct SimilarIndex<'a> {
    artist: Vec<&'a str>,
    group: Option<&'a str>,
    genres: Vec<&'a str>,
    tags: Vec<&'a str>,
    lookup: &'a Similar,
}

impl<'a> SimilarIndex<'a> {
    fn new(lookup: &'a Similar) -> Self {
        fn names(list: &[String]) -> Vec<&str> {
            list.iter().map(String::as_str).collect()
        }
        Self {
            artist: lookup.artist_mbid.as_deref().into_iter().collect(),
            group: lookup.release_group_mbid.as_deref(),
            genres: names(&lookup.genres),
            tags: names(&lookup.tags),
            lookup,
        }
    }
}

impl CatalogueIndex for SimilarIndex<'_> {
    fn similarity(&self, _: &str) -> Option<Similarity<'_>> {
        Some(Similarity {
            artist_mbids: &self.artist,
            release_group_mbid: self.group,
            genres: &self.genres,
            tags: &self.tags,
        })
    }

    fn matching_recordings(&self, query: Match<'_>) -> Vec<&str> {
        let list = match query {
            Match::Artist(ids) if ids == self.artist.as_slice() => &self.lookup.recordings,
            Match::ReleaseGroup(id) if self.group == Some(id) => {
                &self.lookup.release_group_recordings
            }
            Match::GenreOrTag { genres, tags }
                if genres == self.genres.as_slice() && tags == self.tags.as_slice() =>
            {
                &self.lookup.label_recordings
            }
            _ => return Vec::new(),
        };
        list.iter().map(String::as_str).collect()
    }
}

async fn playable_track(client: &Client, recording_mbid: &str) -> Option<Track> {
    let mut track = Track {
        recording_mbid: recording_mbid.to_owned(),
        duration: Duration::ZERO,
    };
    let metadata = client.track(&track).await.ok()?;
    track.duration = Duration::from_millis(metadata["duration_ms"].as_u64()?);
    (metadata["mbid"].as_str() == Some(recording_mbid)
        && !track.duration.is_zero()
        && track.duration <= MAX_TRACK_LENGTH)
        .then_some(track)
}

#[derive(Deserialize)]
struct Confirmed {
    attempt_id: String,
    show_name: bool,
    display_name: Option<String>,
}

pub(super) async fn decode<T: DeserializeOwned>(
    mut response: reqwest::Response,
    limit: usize,
) -> Option<T> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

impl Session {
    pub(super) fn autoplay_revision(&self) -> Option<u64> {
        if self.stopped || self.is_paused() || self.job.is_some() {
            return None;
        }
        self.queue.autoplay_revision()
    }
}

impl Shared {
    fn autoplay_request(&self, suffix: &str) -> reqwest::RequestBuilder {
        self.autoplay
            .http
            .post(format!("{}{suffix}", self.autoplay.endpoint))
            .header(SESSION, self.key.expose().clone())
            .header("x-music-epoch", self.autoplay.epoch.clone())
    }

    pub(super) async fn run_autoplay(self: Arc<Self>, client: Arc<Client>) {
        let mut checked = None;
        loop {
            self.autoplay_ready.notified().await;
            let revision = self.lock().ok().and_then(|s| s.autoplay_revision());
            if let Some(revision) = revision.filter(|r| Some(*r) != checked) {
                checked = Some(revision);
                let _ = self.pick(revision, &client).await;
            }
        }
    }

    async fn pick(&self, revision: u64, client: &Client) -> Option<()> {
        let seed = self
            .lock()
            .ok()?
            .queue
            .last_played_mbid()
            .map(str::to_owned);
        let response = self
            .autoplay_request("/candidates")
            .header("x-music-seed", seed.as_deref().unwrap_or_default())
            .timeout(Duration::from_secs(9))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let lookup: Lookup = decode(response, 1024 * 1024).await?;
        if let Some(found) = &lookup.similar {
            let index = SimilarIndex::new(found);
            let recording = {
                let session = self.lock().ok()?;
                if session.autoplay_revision() != Some(revision) {
                    return None;
                }
                similar::pick(&index, seed.as_deref()?, &session.queue, &mut rand::rng())?
            };
            let track = playable_track(client, recording).await?;
            self.autoplay_request("/similar")
                .timeout(Duration::from_secs(6))
                .json(&json!({
                    "switch_revision": lookup.switch_revision,
                    "queue_revision": revision,
                    "recording_mbid": recording,
                    "duration_ms": track.duration.as_millis(),
                }))
                .send()
                .await
                .ok()?
                .error_for_status()
                .ok()?;
            return Some(());
        }
        let mut lists = HashMap::<_, Vec<_>>::new();
        for row in lookup.favorites.as_ref()? {
            let member = row.user_id.parse::<NonZeroU64>().ok()?.get();
            lists.entry(member).or_default().push(Favorite {
                member,
                recording_mbid: &row.recording_mbid,
                version: &row.candidate_version,
            });
        }
        let options = {
            let session = self.lock().ok()?;
            if session.autoplay_revision() != Some(revision) {
                return None;
            }
            let verified: HashSet<_> = lists.keys().copied().collect();
            candidates(
                &verified,
                lists.into_values().collect(),
                &session.queue,
                &mut rand::rng(),
            )
        };
        for favorite in options {
            if self.lock().ok()?.autoplay_revision() != Some(revision) {
                break;
            }
            let Some(track) = playable_track(client, favorite.recording_mbid).await else {
                continue;
            };
            if self
                .commit_pick(revision, lookup.switch_revision, favorite, track)
                .await
                != Err(StatusCode::UNPROCESSABLE_ENTITY)
            {
                break;
            }
        }
        Some(())
    }

    pub(super) async fn commit_pick(
        &self,
        revision: u64,
        switch_revision: u64,
        favorite: Favorite<'_>,
        track: Track,
    ) -> Result<(), StatusCode> {
        let mut rng = [0; 16];
        OsRng
            .try_fill_bytes(&mut rng)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let attempt_id = format!("{:032x}", u128::from_be_bytes(rng));
        let confirmation = Confirmation {
            guild_id: self.autoplay.guild.to_string(),
            user_id: favorite.member.to_string(),
            recording_mbid: track.recording_mbid.clone(),
            candidate_version: favorite.version.to_owned(),
            attempt_id: attempt_id.clone(),
        };
        // Start the actor's clock before GuildMusic starts its own turn.
        let now = TurnDeadline::now();
        let expires = now + TURN;
        let request = self
            .autoplay_request("")
            .json(&json!({ "confirmation": confirmation, "switch_revision": switch_revision }));
        {
            let mut session = self.lock()?;
            if session.pick.as_ref().is_some_and(|pick| pick.expires > now)
                || session.autoplay_revision() != Some(revision)
                || session.queue.recently_played(&track.recording_mbid)
            {
                return Err(StatusCode::CONFLICT);
            }
            session.pick = Some(Pick {
                confirmation,
                track,
                revision,
                expires,
                reserved: false,
            });
        }
        let response = timeout_at(expires, async {
            let response = request.send().await.ok()?;
            let status = response.status();
            let body = if status == StatusCode::OK {
                decode::<Confirmed>(response, 1024).await
            } else {
                None
            };
            Some((status, body))
        })
        .await
        .ok()
        .flatten();
        let (status, confirmed) = response.unwrap_or((StatusCode::CONFLICT, None));
        let confirmed = confirmed.filter(|body| body.attempt_id == attempt_id);
        let result = self.lock()?.finish_pick(
            &attempt_id,
            confirmed.as_ref().map(|body| body.show_name),
            confirmed.and_then(|body| body.display_name),
        );
        self.settled.notify_waiters();
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            return Err(status);
        }
        result
    }
}
