//! NNTune playback for one assigned voice channel per container.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use music_core::queue::Track;
use reqwest::{header, RequestBuilder, Response, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::time::{sleep, timeout_at, Instant as TokioInstant};

const RANGE: u64 = 4 * 1024 * 1024;
const TIMEOUT: u64 = 10;
/// Many songs outlast reqwest's 90 s, and then the next one starts by connecting again.
/// Cloudflare, in front of NNTune, closes a connection that has been idle for 400 s.
const KEEP_CONNECTED: Duration = Duration::from_secs(350);
const RANGE_BUDGET: Duration = Duration::from_secs(15);
const RANGE_BACKOFF_MS: [u64; 3] = [100, 200, 400];
const LEASE_TTL: u64 = 45;
const FIXED_LEASE_TTL: u64 = 900;
/// A fixed grant is replaced this early so a throttled replacement can retry.
const RETRY_LEAD: u64 = 30;
const RETRY_CAP: u32 = 3;

#[cfg(feature = "fixture")]
#[path = "fixtures/transport.rs"]
mod fixture;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Busy,
    Closed,
    Contract,
    Transport,
    /// NNTune refused the account key (401 or 403); retrying cannot succeed.
    Refused(StatusCode),
    Status(StatusCode),
}

fn now() -> u64 {
    time::OffsetDateTime::now_utc().unix_timestamp().max(0) as u64
}

pub struct Client {
    api: Url,
    stream: Option<Url>,
    access: Option<(header::HeaderValue, header::HeaderValue)>,
    key: String,
    session_id: Option<String>,
    /// The status of the first play-path refusal of this key, or zero.
    refused: AtomicU16,
    /// NNTune gave this client a fixed grant and it has no session ID.
    unpinned: AtomicBool,
    http: reqwest::Client,
    #[cfg(any(test, feature = "fixture"))]
    capture: Option<Capture>,
}

#[cfg(any(test, feature = "fixture"))]
type Capture = Box<dyn Fn(reqwest::Request) -> Result<Response, Error> + Send + Sync>;

impl Client {
    pub fn new(base: &str, key: &str) -> Result<Self, Error> {
        let api = endpoint(base, "/")?;
        if !key.starts_with("ntk_") {
            return Err(Error::Contract);
        }
        // reqwest's no-provider rustls build uses the process default; keep it
        // aws-lc-rs (hybrid X25519MLKEM768 first) when the host has not set one.
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
        let http = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(TIMEOUT))
            .pool_idle_timeout(KEEP_CONNECTED)
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            api,
            stream: None,
            access: None,
            key: key.to_owned(),
            session_id: None,
            refused: AtomicU16::new(0),
            unpinned: AtomicBool::new(false),
            http,
            #[cfg(any(test, feature = "fixture"))]
            capture: None,
        })
    }

    /// Pin the stream origin and bind optional Access credentials to API requests.
    pub fn with_stream(
        mut self,
        origin: &str,
        access: Option<(&str, &str)>,
    ) -> Result<Self, Error> {
        self.stream = Some(endpoint(origin, "/")?);
        let sensitive = |raw: &str| {
            if !(1..=512).contains(&raw.len()) || !raw.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                return Err(Error::Contract);
            }
            let mut value = header::HeaderValue::from_str(raw).map_err(|_| Error::Contract)?;
            value.set_sensitive(true);
            Ok(value)
        };
        if let Some((id, secret)) = access {
            self.access = Some((sensitive(id)?, sensitive(secret)?));
        }
        Ok(self)
    }

    pub async fn track(&self, track: &Track) -> Result<Value, Error> {
        self.api(&format!("/v1/tracks/{}", recording_id(track)?), None)
            .await
    }

    /// Use the same opaque session for every playback by one pool identity.
    pub fn with_session_id(mut self, id: &str) -> Result<Self, Error> {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Contract);
        }
        self.session_id = Some(id.to_owned());
        Ok(self)
    }

    /// NNTune refused this key on a play, heartbeat or end; no later play can succeed.
    pub fn refused(&self) -> Option<StatusCode> {
        StatusCode::from_u16(self.refused.load(Ordering::Relaxed)).ok()
    }

    /// NNTune gave a fixed grant, which needs [`Client::with_session_id`]; renewable grants do not.
    pub fn needs_session_id(&self) -> bool {
        self.unpinned.load(Ordering::Relaxed)
    }

    async fn api<T: DeserializeOwned>(&self, path: &str, body: Option<Value>) -> Result<T, Error> {
        let mut url = self.api.clone();
        url.set_path(path);
        let request = match body {
            Some(body) => self.http.post(url).json(&body),
            None => self.http.get(url),
        };
        let request = match &self.access {
            Some((id, secret)) => request
                .header("cf-access-client-id", id.clone())
                .header("cf-access-client-secret", secret.clone()),
            None => request,
        };
        let response = self.send(request.bearer_auth(&self.key)).await?;
        let body = match response.status() {
            StatusCode::OK => bounded(response, 64 * 1024).await?,
            StatusCode::TOO_MANY_REQUESTS => return Err(Error::Busy),
            status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                return Err(Error::Refused(status))
            }
            status => return Err(Error::Status(status)),
        };
        serde_json::from_slice(&body).map_err(|_| Error::Contract)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, Error> {
        let request = request.build().map_err(|_| Error::Contract)?;
        #[cfg(any(test, feature = "fixture"))]
        if let Some(capture) = &self.capture {
            return capture(request);
        }
        let response = self.http.execute(request).await;
        response.map_err(|_| Error::Transport)
    }
}

async fn bounded(mut response: Response, max: usize) -> Result<Vec<u8>, Error> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
        if chunk.len() > max - buffer.len() {
            return Err(Error::Contract);
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

fn endpoint(raw: &str, path: &str) -> Result<Url, Error> {
    let url = Url::parse(raw).map_err(|_| Error::Contract)?;
    let host = url.domain().ok_or(Error::Contract)?;
    let allowed_host = host == "nntune.com" || host.ends_with(".nntune.com");
    let allowed_url = allowed_host && url.as_str() == format!("https://{host}{path}");
    allowed_url.then_some(url).ok_or(Error::Contract)
}

pub fn recording_id(track: &Track) -> Result<&str, Error> {
    catalogue_id(&track.recording_mbid)
}

fn catalogue_id(id: &str) -> Result<&str, Error> {
    let valid = id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    valid.then_some(id).ok_or(Error::Contract)
}

#[derive(Deserialize)]
struct Play {
    grant: String,
    stream_url: String,
    play_id: String,
    lease_epoch: u64,
    expires_at: u64,
    lease_expires_at: u64,
    heartbeat_interval_secs: Heartbeat,
    #[serde(skip)]
    session: String,
    #[serde(skip)]
    track: String,
    #[serde(skip)]
    heartbeat_at: u64,
    #[serde(skip)]
    throttled: u32,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(untagged)]
enum Heartbeat {
    Interval(u64),
    Fixed(()),
}

impl Play {
    fn receipt(&self) -> Value {
        json!({"session_id": self.session, "play_id": self.play_id, "lease_epoch": self.lease_epoch})
    }

    fn fixed(&self) -> bool {
        matches!(self.heartbeat_interval_secs, Heartbeat::Fixed(()))
    }

    /// The latest start of a request that still finishes before either expiry.
    fn latest_start(&self) -> u64 {
        let deadline = self.expires_at.min(self.lease_expires_at);
        deadline.saturating_sub(TIMEOUT + 1)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EndState {
    Released,
    Expired,
    Superseded,
}

#[derive(Deserialize)]
struct EndAck {
    lease: EndState,
    lease_epoch: u64,
}

/// One instance per channel assignment. Drive `maintain` at `wake_at`, including
/// while paused. Await `stop` before releasing the assignment to another channel.
pub struct Playback {
    client: Arc<Client>,
    play: Option<Play>,
    uncertain: Option<(Instant, Option<Value>)>,
    closed: bool,
}

impl Playback {
    pub fn new(client: Arc<Client>) -> Self {
        Self {
            client,
            play: None,
            uncertain: None,
            closed: false,
        }
    }

    pub fn wake_at(&self) -> Option<u64> {
        self.play.as_ref().map(|p| {
            let renew_at = p.expires_at.saturating_sub(TIMEOUT + 1);
            let lease_at = if p.fixed() {
                p.lease_expires_at.saturating_sub(TIMEOUT + 1)
            } else {
                p.lease_expires_at
            };
            renew_at.min(p.heartbeat_at).min(lease_at)
        })
    }

    pub async fn advance(&mut self, track: &Track) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        let id = recording_id(track)?;
        self.end().await?;
        self.issue(id, None).await
    }

    async fn issue(&mut self, track: &str, previous: Option<Play>) -> Result<(), Error> {
        let session = previous
            .as_ref()
            .map(|play| play.session.clone())
            .or_else(|| self.client.session_id.clone())
            .unwrap_or_else(|| format!("{:032x}", rand::random::<u128>()));
        let mut payload = json!({"track_id": track, "session_id": session});
        if let Some(play) = &previous {
            payload["play_id"] = json!(play.play_id);
        }
        self.fence(previous.as_ref().map(Play::receipt));
        let result = self.call("/v1/plays", payload).await;
        if matches!(result, Err(Error::Busy | Error::Refused(_))) && previous.is_none() {
            self.uncertain = None;
        }
        let mut play: Play = result?;
        let id = &play.play_id;
        let exact = previous.is_none_or(|p| p.play_id == *id && p.lease_epoch == play.lease_epoch);
        if !exact
            || !(1..=128).contains(&id.len())
            || id.contains(|c: char| !c.is_ascii_alphanumeric() && !"-_".contains(c))
        {
            self.fence(None);
            return Err(Error::Contract);
        }
        play.session = session;
        if play.fixed() {
            if self.client.session_id.is_none() {
                self.client.unpinned.store(true, Ordering::Relaxed);
                return Err(Error::Contract);
            }
            self.uncertain = None;
        } else {
            self.fence(Some(play.receipt()));
        }
        let time = now();
        let (lease_ttls, heartbeat_at) = match play.heartbeat_interval_secs {
            Heartbeat::Interval(seconds @ 1..=15) => (1..=LEASE_TTL, time + seconds),
            // A service-account play can only be replaced by a new play on
            // the same session. NNTune gives it neither heartbeat nor end.
            Heartbeat::Fixed(()) => ((TIMEOUT + 2)..=FIXED_LEASE_TTL, u64::MAX),
            Heartbeat::Interval(_) => return Err(Error::Contract),
        };
        let stream = endpoint(&play.stream_url, &format!("/play/{track}"))?;
        if self
            .client
            .stream
            .as_ref()
            .is_some_and(|origin| stream.origin() != origin.origin())
        {
            return Err(Error::Contract);
        }
        play.stream_url = stream.into();
        let lease_ttl = play.lease_expires_at.saturating_sub(time);
        if play.expires_at <= time + TIMEOUT + 1 || !lease_ttls.contains(&lease_ttl) {
            return Err(Error::Contract);
        }
        play.track = track.into();
        play.heartbeat_at = if play.fixed() {
            let usable = play.latest_start().saturating_sub(time);
            time + usable - usable.min(RETRY_LEAD).min(usable / 2)
        } else {
            heartbeat_at
        };
        self.play = Some(play);
        self.uncertain = None;
        Ok(())
    }

    pub async fn maintain(&mut self) -> Result<(), Error> {
        let time = now();
        if time < self.wake_at().ok_or(Error::Closed)? {
            return Ok(());
        }
        let mut play = self.play.take().ok_or(Error::Closed)?;
        let heartbeat = match play.heartbeat_interval_secs {
            Heartbeat::Fixed(()) => return self.replace(play).await,
            Heartbeat::Interval(seconds) => seconds,
        };
        self.fence(Some(play.receipt()));
        if time >= play.lease_expires_at {
            self.end().await?;
            return self.issue(&play.track, None).await;
        }
        if time + TIMEOUT + 1 >= play.expires_at {
            return self.issue(&play.track.clone(), Some(play)).await;
        }
        let ack: Value = self.call("/v1/plays/heartbeat", play.receipt()).await?;
        let expiry = ack["lease_expires_at"].as_u64().unwrap_or_default();
        let active = ack["lease"] == "active" && ack["lease_epoch"] == play.lease_epoch;
        if !active || !(1..=LEASE_TTL).contains(&expiry.saturating_sub(now())) {
            return Err(Error::Contract);
        }
        play.lease_expires_at = expiry;
        play.heartbeat_at = time + heartbeat;
        self.play = Some(play);
        self.uncertain = None;
        Ok(())
    }

    /// Replace a service-account grant. NNTune throttling keeps the current
    /// grant and retries with backoff that ends before either expiry; any other
    /// failure, or throttling past that window, ends playback.
    async fn replace(&mut self, mut play: Play) -> Result<(), Error> {
        let track = play.track.clone();
        match self.issue(&track, None).await {
            Err(Error::Busy) => {
                let backoff = 1u64 << play.throttled.min(RETRY_CAP);
                let time = now();
                let retry_at = (time + backoff).min(play.latest_start());
                if retry_at <= time {
                    return Err(Error::Busy);
                }
                play.throttled += 1;
                play.heartbeat_at = retry_at;
                self.play = Some(play);
                Ok(())
            }
            result => result,
        }
    }

    /// Every play-path request records a key refusal on the shared client.
    async fn call<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<T, Error> {
        let result = self.client.api(path, Some(body)).await;
        if let Err(Error::Refused(status)) = result {
            let refused = &self.client.refused;
            let _ =
                refused.compare_exchange(0, status.as_u16(), Ordering::Relaxed, Ordering::Relaxed);
        }
        result
    }

    fn fence(&mut self, receipt: Option<Value>) {
        let window = Duration::from_secs(TIMEOUT + LEASE_TTL);
        self.uncertain = Some((Instant::now() + window, receipt));
    }

    async fn end(&mut self) -> Result<(), Error> {
        if let Some(play) = self.play.take() {
            if !play.fixed() {
                self.fence(Some(play.receipt()));
            }
        }
        let pending = self.uncertain.as_ref();
        if let Some((_, receipt)) = pending.filter(|(until, _)| Instant::now() < *until) {
            let receipt = receipt.clone().ok_or(Error::Busy)?;
            let id = receipt["play_id"].as_str().ok_or(Error::Contract)?;
            let epoch = receipt["lease_epoch"].as_u64().ok_or(Error::Contract)?;
            let path = format!("/v1/plays/{id}/end");
            let body = json!({"session_id": receipt["session_id"], "lease_epoch": epoch});
            let ack: EndAck = self.call(&path, body).await?;
            if !matches!(ack.lease, EndState::Superseded) && ack.lease_epoch != epoch {
                return Err(Error::Contract);
            }
        }
        self.uncertain = None;
        Ok(())
    }

    pub async fn stop(&mut self) -> Result<(), Error> {
        self.closed = true;
        self.end().await
    }

    /// Request up to 4 MiB at an offset. This returns once the response headers
    /// pass; the body follows through [`Range::chunk`] without borrowing `self`.
    pub async fn range(&mut self, offset: u64) -> Result<Range, Error> {
        self.maintain().await?;
        let play = self.play.as_ref().ok_or(Error::Closed)?;
        let expires = Duration::from_secs(play.expires_at.min(play.lease_expires_at));
        let since_epoch = UNIX_EPOCH.elapsed().unwrap_or_default();
        let mut range = Range {
            client: self.client.clone(),
            url: play.stream_url.clone(),
            grant: play.grant.clone(),
            next: offset,
            last: offset.saturating_add(RANGE - 1),
            end: offset,
            total: None,
            response: None,
            deadline: TokioInstant::now() + RANGE_BUDGET.min(expires.saturating_sub(since_epoch)),
            backoffs: RANGE_BACKOFF_MS.into_iter(),
        };
        range.retrying(false).await?;
        Ok(range)
    }
}

/// One range of the current play whose status and `Content-Range` passed.
pub struct Range {
    client: Arc<Client>,
    url: String,
    grant: String,
    /// Offset of the next byte to hand over; a retry resumes here.
    next: u64,
    last: u64,
    end: u64,
    total: Option<u64>,
    response: Option<Response>,
    deadline: TokioInstant,
    backoffs: std::array::IntoIter<u64, 3>,
}

impl Range {
    /// The offset after this range's last byte. Equal to its start at EOF.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Size of the whole stream.
    pub fn total(&self) -> u64 {
        self.total.unwrap_or_default()
    }

    /// The next bytes of the body as they arrive, or `None` after the last one.
    /// A body that is longer or shorter than declared is an error, and the last
    /// bytes are handed over only once the body ends exactly there.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if self.next == self.end {
            return Ok(None);
        }
        self.retrying(true).await
    }

    /// The deadline covers requests, body reads, and backoff.
    async fn retrying(&mut self, body: bool) -> Result<Option<Vec<u8>>, Error> {
        loop {
            let deadline = self.deadline;
            if TokioInstant::now() >= deadline {
                return Err(Error::Transport);
            }
            let mut after = None;
            let result = timeout_at(deadline, self.attempt(body, &mut after))
                .await
                .map_err(|_| Error::Transport)?;
            let error = match result {
                Err(error @ (Error::Transport | Error::Status(_))) => error,
                complete => return complete,
            };
            self.response = None;
            let Some(backoff) = self.backoffs.next() else {
                return Err(error);
            };
            let wait = after.unwrap_or(Duration::from_millis(backoff));
            if wait >= deadline.saturating_duration_since(TokioInstant::now()) {
                return Err(error);
            }
            sleep(wait).await;
        }
    }

    async fn attempt(
        &mut self,
        body: bool,
        after: &mut Option<Duration>,
    ) -> Result<Option<Vec<u8>>, Error> {
        if self.response.is_none() {
            self.connect(after).await?;
        }
        let Some(response) = self.response.as_mut().filter(|_| body) else {
            return Ok(None);
        };
        let left = self.end - self.next;
        let bytes = piece(response).await?.ok_or(Error::Contract)?;
        let size = bytes.len() as u64;
        if size > left || (size == left && piece(response).await?.is_some()) {
            return Err(Error::Contract);
        }
        self.next += size;
        Ok(Some(bytes))
    }

    async fn connect(&mut self, after: &mut Option<Duration>) -> Result<(), Error> {
        let request = self
            .client
            .http
            .get(&self.url)
            .bearer_auth(&self.grant)
            .header(header::RANGE, format!("bytes={}-{}", self.next, self.last));
        let response = self.client.send(request).await?;
        let status = response.status();
        if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT
                | StatusCode::TOO_MANY_REQUESTS
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        ) {
            *after = retry_after(response.headers(), SystemTime::now());
            return Err(Error::Status(status));
        }
        let (end, total) = checked_range(&response, self.next, self.last)?;
        if self
            .total
            .replace(total)
            .is_some_and(|known| known != total)
        {
            return Err(Error::Contract);
        }
        self.end = end;
        self.response = Some(response);
        Ok(())
    }
}

async fn piece(response: &mut Response) -> Result<Option<Vec<u8>>, Error> {
    while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
        if !chunk.is_empty() {
            return Ok(Some(chunk.into()));
        }
    }
    Ok(None)
}

fn retry_after(headers: &header::HeaderMap, received_at: SystemTime) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(received_at).unwrap_or_default())
}

/// The offset after the answered bytes, and the stream size.
fn checked_range(response: &Response, offset: u64, last: u64) -> Result<(u64, u64), Error> {
    let mut ranges = response
        .headers()
        .get_all(header::CONTENT_RANGE)
        .into_iter();
    let (bounds, total) = ranges
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("bytes ")?.split_once('/'))
        .ok_or(Error::Contract)?;
    if ranges.next().is_some() || !total.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::Contract);
    }
    let total: u64 = total.parse().map_err(|_| Error::Contract)?;
    let status = response.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE && bounds == "*" && offset >= total {
        return Ok((offset, total));
    }
    let last = last.min(total.saturating_sub(1));
    if status != StatusCode::PARTIAL_CONTENT
        || total <= offset
        || bounds != format!("{offset}-{last}")
    {
        return Err(Error::Contract);
    }
    Ok((last + 1, total))
}

#[cfg(test)]
mod tests;
