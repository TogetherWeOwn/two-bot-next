use serde::Serialize;

#[derive(Serialize)]
pub struct ListenPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listened_at: Option<u64>,
    pub track_metadata: SongDetails<'a>,
}

#[derive(Serialize)]
pub struct SongDetails<'a> {
    pub artist_name: &'a str,
    pub track_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<&'a str>,
    pub additional_info: MusicBrainzIds<'a>,
}

#[derive(Serialize)]
pub struct MusicBrainzIds<'a> {
    pub recording_mbid: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_mbid: Option<&'a str>,
    pub artist_mbids: &'a [&'a str],
}
