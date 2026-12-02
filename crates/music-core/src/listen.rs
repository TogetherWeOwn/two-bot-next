use serde::Serialize;

#[derive(Serialize)]
pub struct ListenPayload {
    /// Omit for a playing-now update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listened_at: Option<u64>,
    pub track_metadata: SongDetails,
}

#[derive(Serialize)]
pub struct SongDetails {
    pub artist_name: String,
    pub track_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
    pub additional_info: MusicBrainzIds,
}

#[derive(Serialize)]
pub struct MusicBrainzIds {
    pub recording_mbid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_mbid: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artist_mbids: Vec<String>,
}
