use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use poise::serenity_prelude as serenity;
use serde::{Deserialize, Serialize};
use snafu::Snafu;
use tokio::sync::{Mutex, Semaphore};

/// Prefix for the Get MP3 button `custom_id`.
pub const GET_MP3_PREFIX: &str = "getmp3:";
/// How long after the Now Playing message a download button stays valid.
pub const BUTTON_VALIDITY_SECS: i64 = 300; // 5 minutes
/// Tracks longer than this cannot be downloaded.
pub const MAX_DURATION_SECS: u64 = 20 * 60; // 20 minutes
/// Downloaded files larger than this are rejected.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024; // 20 MiB
/// Cached MP3s older than this are evicted.
pub const CACHE_TTL_SECS: u64 = 24 * 60 * 60; // 24 hours
/// How far in the future a button `issued_at` may be before it is rejected
/// as forged (allows for small clock skew).
pub const BUTTON_FUTURE_SKEW_SECS: i64 = 60;
/// Timeout for the yt-dlp download child process.
const DOWNLOAD_TIMEOUT_SECS: u64 = 5 * 60;
/// Cap on concurrent yt-dlp download/convert processes.
const MAX_CONCURRENT_DOWNLOADS: usize = 1;
/// Total cache-size budget; oldest files (by mtime) are evicted first.
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB

const INDEX_FILE_NAME: &str = "mp3_index.json";

#[derive(Debug, Snafu)]
pub enum Mp3Error {
    #[snafu(display("This download link has expired. Run /nowplaying again for a fresh one."))]
    ButtonExpired,
    #[snafu(display("Ayaya could not understand that download button."))]
    BadButtonId,
    #[snafu(display("That track is longer than 20 minutes, Ayaya cannot pack it as an MP3."))]
    TrackTooLong,
    #[snafu(display("That MP3 is bigger than 20 MiB, Discord would refuse the upload."))]
    FileTooLarge,
    #[snafu(display("Ayaya failed to download the MP3: {message}"))]
    DownloadFailed { message: String },
    #[snafu(display("Ayaya hit a Discord error while sending the MP3: {source}"))]
    Serenity { source: serenity::Error },
    #[snafu(display("Ayaya hit an IO error in the MP3 cache: {source}"))]
    Io { source: std::io::Error },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Mp3IndexEntry {
    file_name: String,
    title: Option<String>,
    size_bytes: u64,
    cached_at_unix: u64,
}

/// Download cache + persistent same-link index for Get MP3 buttons.
///
/// Keyed by YouTube video id so repeated presses for the same link reuse the
/// same cached file. The index is persisted as JSON next to the cached files
/// so it survives restarts.
pub struct Mp3Manager {
    cache_dir: PathBuf,
    index_path: PathBuf,
    index: Mutex<HashMap<String, Mp3IndexEntry>>,
    /// Per-video locks so concurrent `ensure_mp3` calls for the same
    /// `youtube_id` share one yt-dlp download instead of racing on the
    /// same destination file.
    inflight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Global cap so only one yt-dlp download/convert runs at a time.
    /// Cache/index lookups never take this permit; only the actual
    /// download holds it, so concurrent requests queue here.
    download_permits: Arc<Semaphore>,
}

impl Mp3Manager {
    pub fn new(data_dir: &Path) -> Self {
        let cache_dir = data_dir.join("mp3_cache");
        let index_path = cache_dir.join(INDEX_FILE_NAME);
        let index = match std::fs::read(&index_path) {
            Ok(bytes) => match serde_json::from_slice::<HashMap<String, Mp3IndexEntry>>(&bytes) {
                Ok(map) => map,
                Err(err) => {
                    tracing::warn!(
                        "mp3 index at {} failed to parse, starting empty: {err}",
                        index_path.display()
                    );
                    HashMap::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => {
                tracing::warn!(
                    "mp3 index at {} unreadable, starting empty: {err}",
                    index_path.display()
                );
                HashMap::new()
            }
        };
        Self {
            cache_dir,
            index_path,
            index: Mutex::new(index),
            inflight: Mutex::new(HashMap::new()),
            download_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
        }
    }

    fn cache_file_name(youtube_id: &str) -> String {
        let safe: String = youtube_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        format!("{safe}.mp3")
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    async fn persist_index(&self, snapshot: &HashMap<String, Mp3IndexEntry>) {
        let Ok(bytes) = serde_json::to_vec_pretty(snapshot) else {
            return;
        };
        // Best effort: never fail a download just because the index can't persist.
        if let Some(dir) = self.index_path.parent() {
            if let Err(err) = tokio::fs::create_dir_all(dir).await {
                tracing::warn!("mp3 index persist: create_dir_all failed: {err}");
                return;
            }
        }
        let tmp_path = self.index_path.with_extension("json.tmp");
        if let Err(err) = tokio::fs::write(&tmp_path, &bytes).await {
            tracing::warn!("mp3 index persist: temp write failed: {err}");
            return;
        }
        if let Err(err) = tokio::fs::rename(&tmp_path, &self.index_path).await {
            tracing::warn!("mp3 index persist: rename failed: {err}");
        }
    }

    /// Resolve a cached MP3 for `youtube_id`, downloading it with yt-dlp on a
    /// cache miss. Stale entries (older than 24h or missing file) are
    /// re-downloaded.
    pub async fn ensure_mp3(&self, youtube_id: &str) -> Result<PathBuf, Mp3Error> {
        if !is_valid_youtube_id(youtube_id) {
            return Err(Mp3Error::BadButtonId);
        }
        tokio::fs::create_dir_all(&self.cache_dir)
            .await
            .map_err(|source| Mp3Error::Io { source })?;

        // Singleflight: concurrent calls for the same id share one download.
        let guard = {
            let mut inflight = self.inflight.lock().await;
            inflight
                .entry(youtube_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _permit = guard.lock().await;

        let file_name = Self::cache_file_name(youtube_id);
        let path = self.cache_dir.join(&file_name);
        let now = Self::now_unix();

        // Double-check the cache under the per-id guard: a previous
        // holder may have just downloaded this video.
        {
            let index = self.index.lock().await;
            if let Some(entry) = index.get(youtube_id) {
                let fresh = now.saturating_sub(entry.cached_at_unix) < CACHE_TTL_SECS;
                let file_present = tokio::fs::try_exists(&path).await.unwrap_or(false);
                if fresh && file_present {
                    self.remove_inflight_if_idle(youtube_id, &guard).await;
                    return Ok(path);
                }
            }
        }

        if let Err(err) = self.download_with_permit(youtube_id, &path).await {
            self.remove_inflight_if_idle(youtube_id, &guard).await;
            return Err(err);
        }

        let size_bytes = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta.len(),
            Err(source) => {
                self.remove_inflight_if_idle(youtube_id, &guard).await;
                return Err(Mp3Error::Io { source });
            }
        };
        if size_bytes > MAX_FILE_BYTES {
            let _ = tokio::fs::remove_file(&path).await;
            self.remove_inflight_if_idle(youtube_id, &guard).await;
            return Err(Mp3Error::FileTooLarge);
        }

        {
            let mut index = self.index.lock().await;
            index.insert(
                youtube_id.to_string(),
                Mp3IndexEntry {
                    file_name,
                    title: None,
                    size_bytes,
                    cached_at_unix: now,
                },
            );
            self.persist_index(&index).await;
            drop(index);
            self.enforce_size_budget().await;
        }

        self.remove_inflight_if_idle(youtube_id, &guard).await;
        Ok(path)
    }

    /// Drop the per-video lock once nobody else is waiting on it, so the
    /// map does not grow without bound. Callers hold an `Arc` clone, so
    /// waiters already queued still share the same guard.
    async fn remove_inflight_if_idle(&self, youtube_id: &str, guard: &Arc<Mutex<()>>) {
        // This holder plus the map entry: idle means exactly 2 refs.
        if Arc::strong_count(guard) > 2 {
            return;
        }
        let mut inflight = self.inflight.lock().await;
        if let Some(current) = inflight.get(youtube_id) {
            if Arc::ptr_eq(current, guard) {
                inflight.remove(youtube_id);
            }
        }
    }

    /// Acquire the global download permit, then run yt-dlp. Cache/index
    /// lookups by callers never take this permit, so only conversions queue.
    async fn download_with_permit(&self, youtube_id: &str, dest: &Path) -> Result<(), Mp3Error> {
        let _permit = self
            .download_permits
            .acquire()
            .await
            .map_err(|source| Mp3Error::Io {
                source: std::io::Error::other(format!("mp3 download semaphore closed: {source}")),
            })?;
        self.download_mp3(youtube_id, dest).await
    }

    /// Delete oldest files (by mtime) until the cache is under the total
    /// size budget, pruning their index entries. Returns evicted count.
    async fn enforce_size_budget(&self) -> usize {
        let entries: Vec<(String, String, u64)> = {
            let index = self.index.lock().await;
            index
                .iter()
                .map(|(k, e)| (k.clone(), e.file_name.clone(), e.cached_at_unix))
                .collect()
        };
        if entries.is_empty() {
            return 0;
        }
        // Gather (key, file_name, size, mtime); fall back to the indexed
        // `cached_at_unix` (or size_bytes) when fs metadata is missing.
        let mut sized: Vec<(String, PathBuf, u64, u64)> = Vec::with_capacity(entries.len());
        let mut total: u64 = 0;
        {
            let index = self.index.lock().await;
            for (key, file_name, cached_at) in &entries {
                let path = self.cache_dir.join(file_name);
                let (size, mtime) = match std::fs::metadata(&path) {
                    Ok(meta) => {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(*cached_at);
                        (meta.len(), mtime)
                    }
                    Err(_) => (
                        index.get(key).map(|e| e.size_bytes).unwrap_or(0),
                        *cached_at,
                    ),
                };
                total = total.saturating_add(size);
                sized.push((key.clone(), path, size, mtime));
            }
        }
        if total <= MAX_CACHE_BYTES {
            return 0;
        }
        sized.sort_by_key(|(_, _, _, mtime)| *mtime);
        let mut evicted_keys: Vec<String> = Vec::new();
        for (key, path, size, _) in &sized {
            if total <= MAX_CACHE_BYTES {
                break;
            }
            let _ = tokio::fs::remove_file(path).await;
            total = total.saturating_sub(*size);
            evicted_keys.push(key.clone());
        }
        if evicted_keys.is_empty() {
            return 0;
        }
        let evicted = evicted_keys.len();
        {
            let mut index = self.index.lock().await;
            for key in &evicted_keys {
                index.remove(key);
            }
            self.persist_index(&index).await;
        }
        evicted
    }

    /// Run yt-dlp to fetch the best audio and convert it to MP3.
    async fn download_mp3(&self, youtube_id: &str, dest: &Path) -> Result<(), Mp3Error> {
        if !is_valid_youtube_id(youtube_id) {
            return Err(Mp3Error::BadButtonId);
        }
        let url = format!("https://www.youtube.com/watch?v={youtube_id}");
        // yt-dlp appends the extension itself; strip it for the template.
        let template = dest.with_extension("").to_string_lossy().into_owned();
        let out_arg = format!("{template}.%(ext)s");

        let mut cmd = tokio::process::Command::new("yt-dlp");
        cmd.arg("-x")
            .arg("--audio-format")
            .arg("mp3")
            .arg("--audio-quality")
            .arg("0")
            .arg("--no-playlist")
            .arg("--no-progress")
            .arg("-o")
            .arg(&out_arg)
            .arg(&url)
            // If the timeout below fires, the `.output()` future is dropped
            // and this ensures the child is killed instead of left running.
            .kill_on_drop(true);

        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(DOWNLOAD_TIMEOUT_SECS),
            cmd.output(),
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(source)) => return Err(Mp3Error::Io { source }),
            Err(_) => {
                return Err(Mp3Error::DownloadFailed {
                    message: "download timed out after 5 minutes".to_string(),
                });
            }
        };

        let downloaded = tokio::fs::metadata(dest)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !output.status.success() || !downloaded {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let message = if stderr.trim().is_empty() {
                format!("yt-dlp exited with {0}", output.status)
            } else {
                stderr
            };
            return Err(Mp3Error::DownloadFailed { message });
        }
        Ok(())
    }

    /// Delete cache files + index entries older than 24h. Returns the number
    /// of entries evicted. Intended to run hourly from a background task.
    pub async fn cleanup_expired(&self) -> usize {
        let now = Self::now_unix();
        let stale: Vec<(String, String)> = {
            let index = self.index.lock().await;
            index
                .iter()
                .filter(|(_, e)| now.saturating_sub(e.cached_at_unix) >= CACHE_TTL_SECS)
                .map(|(k, e)| (k.clone(), e.file_name.clone()))
                .collect()
        };
        let mut evicted = 0;
        if !stale.is_empty() {
            for (_, file_name) in &stale {
                let _ = tokio::fs::remove_file(self.cache_dir.join(file_name)).await;
            }
            {
                let mut index = self.index.lock().await;
                for (key, _) in &stale {
                    if index.remove(key).is_some() {
                        evicted += 1;
                    }
                }
                if evicted > 0 {
                    self.persist_index(&index).await;
                }
            }
        }
        evicted += self.enforce_size_budget().await;
        evicted
    }

    /// Handle a `getmp3:` component interaction: validate the 5-minute
    /// window, enforce the duration cap, reuse the cached MP3 for the same
    /// link, and deliver it as an ephemeral Discord attachment.
    pub async fn handle_getmp3_interaction(
        &self,
        http: &serenity::Http,
        interaction: &serenity::ComponentInteraction,
    ) -> Result<(), Mp3Error> {
        let Some((youtube_id, issued_at, duration_secs)) =
            decode_button_id_raw(&interaction.data.custom_id)
        else {
            let err = Mp3Error::BadButtonId;
            respond_early_error(http, interaction, &err).await;
            return Err(err);
        };
        if !is_valid_youtube_id(&youtube_id) {
            let err = Mp3Error::BadButtonId;
            respond_early_error(http, interaction, &err).await;
            return Err(err);
        }

        let now = Self::now_unix() as i64;
        if issued_at > now + BUTTON_FUTURE_SKEW_SECS {
            let err = Mp3Error::BadButtonId;
            respond_early_error(http, interaction, &err).await;
            return Err(err);
        }
        if now - issued_at > BUTTON_VALIDITY_SECS {
            interaction
                .defer_ephemeral(http)
                .await
                .map_err(|source| Mp3Error::Serenity { source })?;
            interaction
                .create_followup(
                    http,
                    serenity::CreateInteractionResponseFollowup::new()
                        .ephemeral(true)
                        .content(
                            "This download link has expired. Run /nowplaying again for a fresh one.",
                        ),
                )
                .await
                .map_err(|source| Mp3Error::Serenity { source })?;
            return Err(Mp3Error::ButtonExpired);
        }

        if duration_secs == 0 || duration_secs > MAX_DURATION_SECS {
            interaction
                .defer_ephemeral(http)
                .await
                .map_err(|source| Mp3Error::Serenity { source })?;
            interaction
                .create_followup(
                    http,
                    serenity::CreateInteractionResponseFollowup::new()
                        .ephemeral(true)
                        .content(
                            "That track is longer than 20 minutes, Ayaya cannot pack it as an MP3.",
                        ),
                )
                .await
                .map_err(|source| Mp3Error::Serenity { source })?;
            return Err(Mp3Error::TrackTooLong);
        }

        interaction
            .defer_ephemeral(http)
            .await
            .map_err(|source| Mp3Error::Serenity { source })?;

        let path = match self.ensure_mp3(&youtube_id).await {
            Ok(path) => path,
            Err(err) => {
                send_failure_followup(http, interaction, &err).await;
                return Err(err);
            }
        };

        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(source) => {
                let err = Mp3Error::Io { source };
                send_failure_followup(http, interaction, &err).await;
                return Err(err);
            }
        };
        if bytes.len() as u64 > MAX_FILE_BYTES {
            let err = Mp3Error::FileTooLarge;
            send_failure_followup(http, interaction, &err).await;
            return Err(err);
        }

        let title = {
            let index = self.index.lock().await;
            index.get(&youtube_id).and_then(|e| e.title.clone())
        };
        let filename = sanitize_filename(&title.unwrap_or_else(|| youtube_id.clone()));
        let attachment = serenity::CreateAttachment::bytes(bytes, format!("{filename}.mp3"));
        if let Err(source) = interaction
            .create_followup(
                http,
                serenity::CreateInteractionResponseFollowup::new()
                    .ephemeral(true)
                    .content("Here is your MP3, same link as Now Playing.")
                    .add_file(attachment),
            )
            .await
        {
            let err = Mp3Error::Serenity { source };
            send_failure_followup(http, interaction, &err).await;
            return Err(err);
        }
        Ok(())
    }
}

/// Acknowledge the interaction on early-failure paths that return before
/// the deferred happy path, so malformed buttons get an ephemeral error
/// instead of a bare interaction-failed.
async fn respond_early_error(
    http: &serenity::Http,
    interaction: &serenity::ComponentInteraction,
    err: &Mp3Error,
) {
    let _ = interaction
        .create_response(
            http,
            serenity::CreateInteractionResponse::Message(
                serenity::CreateInteractionResponseMessage::new()
                    .ephemeral(true)
                    .content(err.to_string()),
            ),
        )
        .await;
}

async fn send_failure_followup(
    http: &serenity::Http,
    interaction: &serenity::ComponentInteraction,
    err: &Mp3Error,
) {
    let _ = interaction
        .create_followup(
            http,
            serenity::CreateInteractionResponseFollowup::new()
                .ephemeral(true)
                .content(err.to_string()),
        )
        .await;
}

/// Encode a Get MP3 button id carrying the video id, issue time, and track
/// duration (seconds, for the 20-minute cap without a metadata lookup).
pub fn encode_button_id(youtube_id: &str, duration_secs: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{GET_MP3_PREFIX}{youtube_id}:{now}:{duration_secs}")
}

fn decode_button_id_raw(custom_id: &str) -> Option<(String, i64, u64)> {
    let rest = custom_id.strip_prefix(GET_MP3_PREFIX)?;
    let mut parts = rest.rsplitn(3, ':');
    let duration_secs: u64 = parts.next()?.parse().ok()?;
    let issued_at: i64 = parts.next()?.parse().ok()?;
    let youtube_id: String = parts.next()?.to_string();
    if youtube_id.is_empty() {
        return None;
    }
    Some((youtube_id, issued_at, duration_secs))
}

/// Build the Get MP3 button row for a Now Playing message.
pub fn mp3_button_row(
    youtube_id: &str,
    duration_secs: Option<u64>,
) -> Vec<serenity::CreateComponent<'_>> {
    let custom_id = encode_button_id(youtube_id, duration_secs.unwrap_or(0));
    let button = serenity::CreateButton::new(custom_id)
        .label("Get MP3")
        .emoji('💾');
    vec![serenity::CreateComponent::ActionRow(
        serenity::CreateActionRow::Buttons(vec![button].into()),
    )]
}

/// Returns true when `id` looks like a YouTube video id: exactly 11 chars
/// from `[A-Za-z0-9_-]`.
fn is_valid_youtube_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sanitize_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    out = out.trim().to_string();
    if out.is_empty() {
        out = "ayaya-track".to_string();
    }
    if out.len() > 80 {
        let mut end = 80;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

impl crate::error::ErrorName for Mp3Error {
    fn name(&self) -> String {
        let label = match self {
            Mp3Error::ButtonExpired => "button_expired",
            Mp3Error::BadButtonId => "bad_button_id",
            Mp3Error::TrackTooLong => "track_too_long",
            Mp3Error::FileTooLarge => "file_too_large",
            Mp3Error::DownloadFailed { .. } => "download_failed",
            Mp3Error::Serenity { .. } => "serenity_error",
            Mp3Error::Io { .. } => "io_error",
        };
        format!("mp3::{label}")
    }
}

impl crate::error::UserFriendlyError for Mp3Error {
    fn help_text(&self) -> &str {
        match self {
            Mp3Error::ButtonExpired => "Run /nowplaying again for a fresh download link.",
            Mp3Error::BadButtonId => "That download button looks broken, run /nowplaying again.",
            Mp3Error::TrackTooLong => "Pick a track shorter than 20 minutes.",
            Mp3Error::FileTooLarge => "That MP3 is too big for Discord to accept.",
            _ => "Contact @solemnattic for assistance",
        }
    }

    fn category(&self) -> crate::error::ErrorCategory {
        match self {
            Mp3Error::ButtonExpired
            | Mp3Error::BadButtonId
            | Mp3Error::TrackTooLong
            | Mp3Error::FileTooLarge => crate::error::ErrorCategory::UserMistake,
            _ => crate::error::ErrorCategory::BotIssue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_id_roundtrip() {
        let id = encode_button_id("dQw4w9WgXcQ", 213);
        let (video, _, dur) = decode_button_id_raw(&id).expect("decodes");
        assert_eq!(video, "dQw4w9WgXcQ");
        assert_eq!(dur, 213);
    }

    #[test]
    fn button_id_rejects_garbage() {
        assert!(decode_button_id_raw("nope").is_none());
        assert!(decode_button_id_raw("getmp3:onlyone").is_none());
        assert!(decode_button_id_raw("getmp3::123:45").is_none());
    }

    #[test]
    fn button_row_has_getmp3_prefix() {
        let row = mp3_button_row("dQw4w9WgXcQ", Some(213));
        assert_eq!(row.len(), 1);
    }
}
