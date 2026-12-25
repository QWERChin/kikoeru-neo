//! HLS for video: the playlist, signed per request, and its segments
//! (contract "M6 接口").

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use neo_core::dto::ErrorCode;
use neo_db::media::TrackFile;
use neo_media::{CacheKey, CachedFile, HlsMode, PLAYLIST, is_segment_name, sign_playlist};
use neo_storage::LocalFile;

use super::{
    AppState, HttpError,
    extract::{ApiPath, ApiQuery, MediaUser, TokenParam, bearer_present},
    media::{named, playable_track, root_path, serve_local},
    playback::{HLS_MIME, cache_key, open_source},
};
use crate::token::{self, Audience};

const MAX_TRACKED_SETS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TrackIdentity {
    scope: Option<PathBuf>,
    track_id: i64,
    root_id: String,
    source_version: i64,
    location_path: Vec<u8>,
    rel_path: Vec<u8>,
}

impl TrackIdentity {
    fn new(state: &AppState, track: &TrackFile) -> Self {
        Self {
            scope: state.data_dir().ok().map(|d| d.root().to_path_buf()),
            track_id: track.id,
            root_id: track.root_id.clone(),
            source_version: track.source_version,
            location_path: track.location_path.clone(),
            rel_path: track.rel_path.clone(),
        }
    }
}

/// Bounded registry of HLS digests bound to each track identity. Keeps
/// previously-issued sets readable while the file or rendition changes without
/// querying remote storage per segment, while refusing cross-track `{set}` IDs.
#[derive(Default)]
struct IssuedSets {
    entries: HashMap<(TrackIdentity, String), u64>,
    order: VecDeque<(u64, (TrackIdentity, String))>,
    next_seq: u64,
}

impl IssuedSets {
    fn record(&mut self, identity: TrackIdentity, digest: &str) {
        let key = (identity, digest.to_owned());
        if self.entries.contains_key(&key) {
            return;
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.order.push_back((seq, key.clone()));
        self.entries.insert(key, seq);
        while self.entries.len() > MAX_TRACKED_SETS {
            let Some((old_seq, old_key)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&old_key).copied() == Some(old_seq) {
                self.entries.remove(&old_key);
            }
        }
    }

    fn contains(&self, identity: &TrackIdentity, digest: &str) -> bool {
        self.entries
            .contains_key(&(identity.clone(), digest.to_owned()))
    }
}

fn issued_sets() -> &'static Mutex<IssuedSets> {
    static SETS: OnceLock<Mutex<IssuedSets>> = OnceLock::new();
    SETS.get_or_init(|| Mutex::new(IssuedSets::default()))
}

fn record_set(state: &AppState, track: &TrackFile, digest: &str) {
    let identity = TrackIdentity::new(state, track);
    issued_sets()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(identity, digest);
}

fn parse_set_digest(set: &str) -> Option<&str> {
    let (digest, generation) = set.split_once('-')?;
    let valid = digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !generation.is_empty()
        && generation.bytes().all(|b| b.is_ascii_digit());
    valid.then_some(digest)
}

async fn matches_track_set(
    state: &AppState,
    track: &TrackFile,
    digest: &str,
) -> Result<bool, HttpError> {
    let identity = TrackIdentity::new(state, track);
    if issued_sets()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&identity, digest)
    {
        return Ok(true);
    }
    if let Some(size) = track.size.and_then(|s| u64::try_from(s).ok()) {
        let path = root_path(track)?.into_bytes();
        for mode in [HlsMode::Transcode, HlsMode::Copy] {
            let key = CacheKey {
                root_id: track.root_id.clone(),
                source_version: track.source_version,
                path: path.clone(),
                size,
                mtime: track.mtime,
                params: mode.params(),
            };
            if key.digest() == digest {
                record_set(state, track, digest);
                return Ok(true);
            }
        }
    }
    let opened = open_source(state, track).await?;
    for mode in [HlsMode::Transcode, HlsMode::Copy] {
        let key = cache_key(track, &opened, mode.params())?;
        if key.digest() == digest {
            record_set(state, track, digest);
            return Ok(true);
        }
    }
    Ok(false)
}

/// `GET/HEAD /api/tracks/{id}/hls/index.m3u8`.
pub async fn playlist(
    State(state): State<AppState>,
    MediaUser(user): MediaUser,
    ApiPath(id): ApiPath<i64>,
    ApiQuery(query): ApiQuery<TokenParam>,
    request_headers: HeaderMap,
) -> Result<Response, HttpError> {
    named(&state, id, async {
        let (set, cached) = published(&state, id).await?;
        // A media token from the query is reused. A request authorized by an
        // API token gets a new media token, so the API token never ends up
        // in a URL.
        let media_token = match query.token.filter(|_| !bearer_present(&request_headers)) {
            Some(token) => token,
            None => {
                state
                    .tokens()
                    .issue(
                        user.id,
                        user.token_version,
                        Audience::Media,
                        token::now_secs(),
                    )
                    .map_err(HttpError::internal)?
                    .token
            }
        };
        let text = tokio::fs::read_to_string(cached.path.join(PLAYLIST))
            .await
            .map_err(HttpError::internal)?;
        Ok((
            [
                (header::CONTENT_TYPE, HLS_MIME),
                // The segment URIs carry a token, so nothing may store it.
                (header::CACHE_CONTROL, "private, no-store"),
            ],
            sign_playlist(&text, &set, &media_token),
        )
            .into_response())
    })
    .await
}

/// `GET/HEAD /api/tracks/{id}/hls/{set}/{segment}`, with Range support.
/// `set` comes from the playlist, so a set published later, for the other
/// rendition or a changed source, never answers for this one.
pub async fn segment(
    State(state): State<AppState>,
    _user: MediaUser,
    ApiPath((id, set, name)): ApiPath<(i64, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    if !is_segment_name(&name) {
        return Err(HttpError::not_found());
    }
    named(&state, id, async {
        let track = playable_track(&state, id).await?;
        if track.kind != "video" {
            return Err(HttpError::not_found());
        }
        let Some(digest) = parse_set_digest(&set) else {
            return Err(not_ready());
        };
        if !matches_track_set(&state, &track, digest).await? {
            return Err(HttpError::not_found());
        }
        let segment = match state.media()?.cache.open_hls_segment(&set, &name) {
            Ok(Some(segment)) => segment,
            Ok(None) => return Err(not_ready()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(HttpError::not_found());
            }
            Err(error) => return Err(HttpError::internal(error)),
        };
        let local = LocalFile {
            file: Arc::new(segment.file.try_clone().map_err(HttpError::internal)?),
            path: name.clone().into(),
            size: segment.len,
            mtime_ms: segment
                .modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_millis()).ok()),
        };
        let response = serve_local(&local, "video/mp2t", &method, &headers, None).await?;
        // The body holds the pin, so eviction leaves the set alone while a
        // segment is being sent.
        let (parts, body) = response.into_parts();
        let body = body.into_data_stream().map(move |chunk| {
            let _pin = &segment;
            chunk
        });
        Ok(Response::from_parts(parts, Body::from_stream(body)))
    })
    .await
}

/// The published HLS set of the track as it is now, with its key digest.
/// A transcode is preferred over a copy, since it exists only after the copy
/// failed to play and the client asked for the fallback.
async fn published(state: &AppState, id: i64) -> Result<(String, CachedFile), HttpError> {
    let media = state.media()?;
    let track = playable_track(state, id).await?;
    if track.kind != "video" {
        return Err(HttpError::not_found());
    }
    let opened = open_source(state, &track).await?;
    for mode in [HlsMode::Transcode, HlsMode::Copy] {
        let key = cache_key(&track, &opened, mode.params())?;
        if let Some(cached) = media.cache.lookup(&key).map_err(HttpError::internal)? {
            let set_id = media
                .cache
                .hls_set_id(&key, &cached)
                .map_err(HttpError::internal)?;
            if let Some(digest) = parse_set_digest(&set_id) {
                record_set(state, &track, digest);
            }
            return Ok((set_id, cached));
        }
    }
    Err(not_ready())
}

fn not_ready() -> HttpError {
    HttpError::new(
        StatusCode::CONFLICT,
        ErrorCode::MediaNotReady,
        "视频还没准备好，请重新播放",
    )
}
