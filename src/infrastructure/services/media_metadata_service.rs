//! Capture-metadata extraction for images **and** videos.
//!
//! Populates `storage.content_metadata.created_at` (and, for images, GPS /
//! camera / orientation / dimensions) so the Photos timeline can group by the
//! real capture date instead of the upload time. DB triggers keep
//! `storage.files.media_sort_date` in sync — fanning out over every file
//! sharing the content on write, and seeding a new file from the existing
//! content row on INSERT — so writing the date is all that is needed; the
//! query/DTO/frontend already consume it.
//!
//! **Keyed by CONTENT, not by file.** These facts are a pure function of the
//! bytes, so N copies of a photo cost one extraction and a copy costs
//! nothing. The row holds no `ref_count` and no FK: it deliberately outlives
//! the file and dies with the BLOB, via `BlobHandler::purge_content_facts`.
//! See `migrations/20261105000000_exif_metadata_content_keyed.sql`.
//!
//! Mirrors [`AudioMetadataService`](super::audio_metadata_service): it is a
//! [`FileLifecycleHook`] wired into the upload pipeline, runs extraction off the
//! Tokio workers (`spawn_blocking`), and is dedup/copy aware.
//!
//! - **Images** — rich EXIF via the existing [`ExifService`] (kamadak-exif:
//!   GPS, camera, orientation, dimensions, capture date), merged with `nom-exif`
//!   which (a) upgrades the capture date to a timezone-correct value
//!   (`OffsetTimeOriginal`) and (b) recovers the date + GPS from files kamadak
//!   rejects entirely with `InvalidFormat("Unexpected next IFD")` — common in
//!   phone/edited photos — where the GPS would otherwise be silently dropped.
//! - **Videos** — container creation time (`mov`/`mp4`/`mkv`) via `nom-exif`,
//!   which seeks the metadata atoms (never loads the whole file) and is
//!   timezone-aware. No EXIF exists for video.
//!
//! **No copy of the file is made.** Videos and documents are parsed through
//! [`BlobSeekReader`], which fetches only the ranges the parser asks for
//! (the `moov` atom of a 12 GiB video, wherever it sits, is a few blocks),
//! holds at most 4 MiB and writes nothing to the temp directory. Images are
//! read into memory, as they always were, up to [`MAX_IMAGE_BUFFER_BYTES`];
//! a larger "image" gets the seeking parser only. Before this, every blob
//! was first written out whole to `OXICLOUD_TEMP_DIR`.

use chrono::{DateTime, FixedOffset, Utc};
use sqlx::PgPool;
use std::io::{Read, Seek};
use std::sync::Arc;
use tracing::info;

use crate::application::ports::file_lifecycle::FileLifecycleHook;
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::file_metadata_repository::FileMetadataRepository;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::blob_seek_reader::BlobSeekReader;
use crate::infrastructure::services::document_date_extractor;
use crate::infrastructure::services::document_format;
use crate::infrastructure::services::exif_service::{ExifMetadata, ExifService};

pub struct MediaMetadataService {
    pool: Arc<PgPool>,
    /// CDC-aware blob reader. Same abstraction `thumbnail_service` uses —
    /// hides both the chunk-manifest concatenation and the underlying
    /// `BlobStorageBackend` wrapper stack.
    dedup: Arc<BlobHandler>,
}

/// Largest image read whole into memory for the EXIF pass.
///
/// kamadak-exif wants the full buffer. Real photos, RAW files included, are
/// far below this; the bound exists so that something huge carrying an
/// `image/*` type cannot be pulled into RAM. Above it only the seeking
/// parser runs: capture date and GPS are still found, the camera,
/// orientation and dimension columns stay empty.
pub const MAX_IMAGE_BUFFER_BYTES: u64 = 256 * 1024 * 1024;

/// What the blocking extractor is handed.
enum MediaSourceInput {
    /// The whole content, for an image within [`MAX_IMAGE_BUFFER_BYTES`].
    Buffered(bytes::Bytes),
    /// Ranged reads against the blob store, for everything else.
    Ranged(BlobSeekReader),
}

impl MediaMetadataService {
    pub fn new(pool: Arc<PgPool>, dedup: Arc<BlobHandler>) -> Self {
        Self { pool, dedup }
    }

    pub fn is_image_file(mime_type: &str) -> bool {
        mime_type.starts_with("image/")
    }

    pub fn is_video_file(mime_type: &str) -> bool {
        mime_type.starts_with("video/")
    }

    /// Whether this service extracts a claimed creation date for this MIME
    /// type.
    ///
    /// Images and video give a capture date plus the media-shaped columns;
    /// documents give the creation date alone, from their own metadata
    /// (`docProps/core.xml`, ODF `meta.xml`, a PDF `/CreationDate`) — see
    /// `document_date_extractor`.
    ///
    /// A document row therefore populates `created_at` and leaves
    /// `camera_make`, `orientation`, `latitude`, `width` and `height` NULL.
    /// Mechanically fine (all nullable), and the reason the table is named
    /// `content_metadata` rather than anything media-flavoured: it holds
    /// facts about content, and only some content is a photograph.
    pub fn handles(mime_type: &str) -> bool {
        Self::is_image_file(mime_type)
            || Self::is_video_file(mime_type)
            || document_format::supports_creation_date("", mime_type)
    }

    fn arc(&self) -> Arc<Self> {
        Arc::new(Self {
            pool: self.pool.clone(),
            dedup: self.dedup.clone(),
        })
    }

    /// Extract capture metadata from a media blob.
    ///
    /// All parsing is synchronous (kamadak-exif + nom-exif), so this MUST only
    /// be called inside `spawn_blocking`. Returns `None` when there is nothing
    /// worth persisting (no EXIF and no capture date) — the caller then skips
    /// the upsert and the file legitimately falls back to its upload date.
    fn extract_blocking(source: MediaSourceInput, mime_type: &str) -> Option<ExifMetadata> {
        match source {
            MediaSourceInput::Buffered(bytes) => {
                // ONE read: kamadak needs the full buffer anyway, and
                // nom-exif 3.6+ parses from in-RAM bytes zero-copy
                // (`MediaSource::from_memory` over the same allocation).
                //
                // Rich EXIF (GPS / camera / orientation / dimensions + naive
                // date) from the proven kamadak extractor.
                let kamadak = ExifService::extract(&bytes);
                // nom-exif complements kamadak: a timezone-correct capture date and,
                // crucially, the date + GPS for files kamadak rejects outright
                // ("Unexpected next IFD"), where `kamadak` is None and the GPS would
                // otherwise be lost. See `merge_image_metadata`.
                merge_image_metadata(kamadak, read_nom_exif_from_bytes(&bytes))
            }
            MediaSourceInput::Ranged(reader) => {
                if Self::is_image_file(mime_type) {
                    // An image too large to buffer: the seeking parser only.
                    merge_image_metadata(None, read_nom_exif_seekable(reader))
                } else if Self::is_video_file(mime_type) {
                    // Videos carry no EXIF — pull the container creation
                    // time only.
                    video_capture_date(reader).map(|dt| ExifMetadata {
                        captured_at: Some(dt),
                        ..Default::default()
                    })
                } else {
                    // A document: the creation date it claims about itself,
                    // and nothing else. Same shape as the video branch — one
                    // date, every media-shaped column left NULL.
                    //
                    // Reads a bounded window rather than the file: one zip
                    // entry, or the PDF trailer.
                    let len = reader.len();
                    document_date_extractor::extract_from(reader, len, mime_type).map(|dt| {
                        ExifMetadata {
                            captured_at: Some(dt),
                            ..Default::default()
                        }
                    })
                }
            }
        }
    }

    /// Extract metadata for one file and persist it (no-op when nothing useful
    /// could be extracted).
    ///
    /// Nothing is copied to the temp directory: see the module docs. Reads
    /// go through `BlobHandler` (CDC-aware, and the wrapper stack handles
    /// encryption + retry + cache).
    ///
    /// Parse capture facts out of one blob and store them against its
    /// content hash.
    ///
    /// Keyed by CONTENT, not by file: EXIF is a pure function of the bytes,
    /// so N copies of a photo cost one extraction and a copy costs nothing.
    /// See `migrations/20261105000000_exif_metadata_content_keyed.sql`.
    pub async fn extract_and_save(
        &self,
        source_hash: &str,
        mime_type: &str,
    ) -> Result<(), DomainError> {
        let source = if Self::is_image_file(mime_type)
            && self.dedup.blob_size(source_hash).await? <= MAX_IMAGE_BUFFER_BYTES
        {
            MediaSourceInput::Buffered(self.dedup.read_blob_bytes(source_hash).await?)
        } else {
            MediaSourceInput::Ranged(BlobSeekReader::open(self.dedup.clone(), source_hash).await?)
        };
        let mime = mime_type.to_string();
        let meta = tokio::task::spawn_blocking(move || Self::extract_blocking(source, &mime))
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "MediaMetadataService",
                    format!("spawn_blocking join error: {e}"),
                )
            })?;

        let Some(meta) = meta else {
            return Ok(());
        };

        FileMetadataRepository::new(self.pool.clone())
            .upsert(source_hash, &meta)
            .await?;
        info!(
            "Saved capture metadata for content {} (captured_at={:?})",
            source_hash, meta.captured_at
        );
        Ok(())
    }

    /// Drop the capture facts for one content hash.
    ///
    /// Content-keyed, so this affects every file sharing those bytes —
    /// which is the point. Called by the reap-time purge, and when a
    /// re-sniff moves a file's type away from media.
    pub async fn delete_metadata_for_content(&self, source_hash: &str) -> Result<(), DomainError> {
        sqlx::query("DELETE FROM storage.content_metadata WHERE source_hash = $1")
            .bind(source_hash)
            .execute(&*self.pool)
            .await
            .map_err(|e| {
                DomainError::database_error(format!("Failed to delete content metadata: {}", e))
            })?;
        Ok(())
    }

    pub fn spawn_extraction_background(service: Arc<Self>, source_hash: String, mime_type: String) {
        crate::common::tenant_context::spawn(async move {
            tracing::info!(
                "📷 Extracting capture metadata for content: {}",
                source_hash
            );
            if let Err(e) = service.extract_and_save(&source_hash, &mime_type).await {
                tracing::warn!("Failed to extract capture metadata: {}", e);
            }
        });
    }

    /// Re-extract, discarding whatever was stored for this content first.
    ///
    /// The delete is keyed on the NEW content hash, not the old one: other
    /// files may still point at the previous bytes and their facts must
    /// survive. Clearing the row we are about to rewrite just stops stale
    /// columns lingering when the new parse yields fewer fields.
    pub fn spawn_extraction_with_delete_background(
        service: Arc<Self>,
        source_hash: String,
        mime_type: String,
    ) {
        crate::common::tenant_context::spawn(async move {
            tracing::info!("📷 Updating capture metadata for content: {}", source_hash);
            let _ = service.delete_metadata_for_content(&source_hash).await;
            if let Err(e) = service.extract_and_save(&source_hash, &mime_type).await {
                tracing::warn!("Failed to update capture metadata: {}", e);
            }
        });
    }

    // `clone_from_source_background` and `clone_or_extract_background` used
    // to live here, mirroring the pair deleted from AudioMetadataService.
    // Both existed ONLY to compensate for file-keying: they copied a
    // metadata row to each new file sharing a blob, with a fallback chain
    // for the race where the source had not been parsed yet.
    //
    // Content-keyed the row is already there, so a copy and a dedup hit are
    // both no-ops. See
    // `migrations/20261105000000_exif_metadata_content_keyed.sql`.
}

/// Capture date + GPS extracted via `nom-exif`.
///
/// `nom-exif` is far more lenient than kamadak-exif, which rejects many
/// real-world EXIF blocks with `InvalidFormat("Unexpected next IFD")` (phones,
/// photo editors, anything carrying a non-standard trailing IFD) and then
/// yields nothing — silently dropping GPS. Reading the date + GPS here lets
/// [`merge_image_metadata`] recover both even when kamadak fails entirely.
#[derive(Debug, Default)]
struct NomExif {
    captured_at: Option<DateTime<Utc>>,
    latitude: Option<f64>,
    longitude: Option<f64>,
}

/// Read a timezone-correct capture instant + GPS from an image's EXIF
/// (`DateTimeOriginal`/`CreateDate` + GPSInfo), or a video/audio container's
/// creation time (`CreateDate`, no GPS). Missing pieces stay `None`.
///
/// `nom-exif` returns an offset-aware `DateTime<FixedOffset>` when the file
/// carries `OffsetTimeOriginal` (or a tz-aware container time); otherwise the
/// naive wall-clock is interpreted as UTC. Either way it is converted to a true
/// UTC instant. GPS is returned as signed decimal degrees.
fn nom_to_utc(ev: &nom_exif::EntryValue) -> Option<DateTime<Utc>> {
    let edt = ev.as_datetime()?;
    let utc0 = FixedOffset::east_opt(0)?;
    Some(edt.or_offset(utc0).with_timezone(&Utc))
}

fn nom_fill_from_exif(exif: &nom_exif::Exif, out: &mut NomExif) {
    use nom_exif::ExifTag;
    out.captured_at = exif
        .get(ExifTag::DateTimeOriginal)
        .and_then(nom_to_utc)
        .or_else(|| exif.get(ExifTag::CreateDate).and_then(nom_to_utc));
    if let Some(gps) = exif.gps_info() {
        out.latitude = gps.latitude_decimal();
        out.longitude = gps.longitude_decimal();
    }
}

/// Image arm: nom-exif fed from the buffer the kamadak pass already read —
/// `MediaSource::from_memory` shares the `Bytes` refcount, so this re-parses
/// without touching the disk again (the old shape re-opened the file once,
/// plus a second time for date-less images). The track fallback stays (fed
/// from the same bytes): it covers MIME-mislabeled rows whose actual
/// container is a video — the only case where it ever produced a date.
fn read_nom_exif_from_bytes(bytes: &bytes::Bytes) -> NomExif {
    use nom_exif::{MediaParser, MediaSource, TrackInfoTag};

    let mut out = NomExif::default();
    let mut parser = MediaParser::new();

    // Images: EXIF DateTimeOriginal → DateTimeDigitized (CreateDate), plus GPS.
    if let Ok(ms) = MediaSource::from_memory(bytes.clone())
        && let Ok(iter) = parser.parse_exif(ms)
    {
        let exif: nom_exif::Exif = iter.into();
        nom_fill_from_exif(&exif, &mut out);
    }

    // Videos / audio containers (mov/mp4/mkv): track creation time.
    if out.captured_at.is_none()
        && let Ok(ms) = MediaSource::from_memory(bytes.clone())
        && let Ok(track) = parser.parse_track(ms)
        && let Some(dt) = track.get(TrackInfoTag::CreateDate).and_then(nom_to_utc)
    {
        out.captured_at = Some(dt);
    }

    out
}

/// Seeking arm: ONE source, dispatched on the sniffed container kind. Matches
/// the old `read_exif(path)`-then-`read_track(path)` observable behaviour
/// exactly — a Track container never parsed as EXIF (the old first open was
/// pure waste) and an Image container never parsed as a track, so the
/// two-open sequence always reduced to a single effective parse.
///
/// Generic over the source so the same code reads a blob through
/// `BlobSeekReader` in production and a file or a synthetic source in
/// tests. `nom-exif` skips what it does not need with `seek`, so a `moov`
/// atom behind gigabytes of `mdat` costs the atom, not the gigabytes —
/// pinned by `a_huge_video_is_probed_by_reading_a_few_kilobytes`.
fn read_nom_exif_seekable<R: Read + Seek>(reader: R) -> NomExif {
    use nom_exif::{MediaKind, MediaParser, MediaSource, TrackInfoTag};

    let mut out = NomExif::default();
    let Ok(ms) = MediaSource::seekable(reader) else {
        return out;
    };
    let mut parser = MediaParser::new();
    match ms.kind() {
        MediaKind::Image => {
            // MIME said video, bytes say image (mislabeled row): same EXIF
            // extraction the old `read_exif(path)` performed.
            if let Ok(iter) = parser.parse_exif(ms) {
                let exif: nom_exif::Exif = iter.into();
                nom_fill_from_exif(&exif, &mut out);
            }
        }
        MediaKind::Track => {
            if let Ok(track) = parser.parse_track(ms)
                && let Some(dt) = track.get(TrackInfoTag::CreateDate).and_then(nom_to_utc)
            {
                out.captured_at = Some(dt);
            }
        }
    }
    out
}

/// The container creation time of a video read from `reader`.
///
/// The video arm of the extractor on its own, for callers and tests that
/// hold a source rather than a blob hash.
pub(crate) fn video_capture_date<R: Read + Seek>(reader: R) -> Option<DateTime<Utc>> {
    read_nom_exif_seekable(reader).captured_at
}

/// Combine kamadak's rich EXIF with nom-exif's date + GPS.
///
/// nom-exif's tz-correct date wins whenever present; its GPS only fills gaps
/// kamadak left (so kamadak's coordinates win when it actually parsed them).
/// When kamadak parsed nothing, a record is still produced if nom-exif found a
/// date or coordinates — otherwise `None`, so the caller skips the upsert and
/// the file legitimately falls back to its upload date.
fn merge_image_metadata(kamadak: Option<ExifMetadata>, nom: NomExif) -> Option<ExifMetadata> {
    match kamadak {
        Some(mut m) => {
            if nom.captured_at.is_some() {
                m.captured_at = nom.captured_at;
            }
            if m.latitude.is_none() {
                m.latitude = nom.latitude;
            }
            if m.longitude.is_none() {
                m.longitude = nom.longitude;
            }
            Some(m)
        }
        None => {
            if nom.captured_at.is_some() || nom.latitude.is_some() || nom.longitude.is_some() {
                Some(ExifMetadata {
                    captured_at: nom.captured_at,
                    latitude: nom.latitude,
                    longitude: nom.longitude,
                    ..Default::default()
                })
            } else {
                None
            }
        }
    }
}

// ─── FileLifecycleHook ───────────────────────────────────────────────────────

impl FileLifecycleHook for MediaMetadataService {
    fn on_file_created(
        &self,
        _file_id: &str,
        blob_hash: &str,
        content_type: &str,
        is_new_blob: bool,
    ) {
        if !Self::handles(content_type) {
            return;
        }
        // Content-keyed: a dedup hit means these facts already exist, so
        // there is nothing to extract and nothing to copy. The new file
        // still gets its `media_sort_date` — the BEFORE INSERT trigger
        // added by this change reads the existing content row, which is
        // the case the old clone-or-extract path was covering in Rust.
        if !is_new_blob {
            return;
        }
        Self::spawn_extraction_background(
            self.arc(),
            blob_hash.to_string(),
            content_type.to_string(),
        );
    }

    fn on_file_copied(
        &self,
        _file_id: &str,
        _blob_hash: &str,
        _content_type: &str,
        _source_file_id: &str,
    ) {
        // No-op: a copy shares the source's blob, so the content-keyed row
        // is already there. This used to clone the row per copy — pure
        // compensation for the old key.
        //
        // It also fixes the recursive folder copy, which fires no Rust
        // hooks at all (the WebDAV `COPY Depth: infinity` path is pure
        // SQL), so file-keyed EXIF was simply never created for
        // recursively-copied photos. Content-keyed, the copy resolves to
        // the existing row with no code involved.
    }

    fn on_file_updated(
        &self,
        _file_id: &str,
        blob_hash: &str,
        content_type: &str,
        _source: crate::application::ports::file_lifecycle::WriteSource,
    ) {
        if !Self::handles(content_type) {
            return;
        }
        // `blob_hash` is the NEW content. Keying the delete on it rather
        // than on the file means other files still pointing at the OLD
        // content keep their facts — their bytes did not change.
        Self::spawn_extraction_with_delete_background(
            self.arc(),
            blob_hash.to_string(),
            content_type.to_string(),
        );
    }

    fn on_file_deleted(&self, _file_id: &str) {
        // Nothing to do, and NOT for the old reason.
        // `storage.content_metadata` is keyed by content, so it has no
        // `file_id` and no cascade: the row deliberately outlives the
        // file, because other files may share those bytes. It dies with
        // the BLOB, via `BlobHandler::purge_content_facts` at reap time.
    }
}

/// The atoms of a minimal MP4, for tests that need a video without shipping
/// one: here, and in the blob-store tests that read one back in ranges.
#[cfg(any(test, feature = "integration_tests"))]
#[allow(dead_code)]
pub(crate) mod synthetic_video {
    /// Seconds between the MP4 epoch (1904-01-01) and the Unix epoch.
    pub const MP4_EPOCH_OFFSET: i64 = 2_082_844_800;
    /// 2021-06-15T12:30:00Z, the creation time written into the synthetic
    /// videos below.
    pub const VIDEO_CREATED_UNIX: i64 = 1_623_760_200;

    pub fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    pub fn ftyp() -> Vec<u8> {
        let mut body = b"isom".to_vec();
        body.extend_from_slice(&0x200u32.to_be_bytes());
        body.extend_from_slice(b"isommp42");
        mp4_box(b"ftyp", &body)
    }

    /// A `moov` atom holding one `mvhd` (version 0) with a creation time.
    pub fn moov(created_unix: i64) -> Vec<u8> {
        let mp4_time = (created_unix + MP4_EPOCH_OFFSET) as u32;
        let mut mvhd = vec![0u8; 4]; // version 0, flags
        mvhd.extend_from_slice(&mp4_time.to_be_bytes()); // creation
        mvhd.extend_from_slice(&mp4_time.to_be_bytes()); // modification
        mvhd.extend_from_slice(&1000u32.to_be_bytes()); // timescale
        mvhd.extend_from_slice(&60_000u32.to_be_bytes()); // duration
        mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate
        mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume
        mvhd.extend_from_slice(&[0u8; 10]); // reserved
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            mvhd.extend_from_slice(&v.to_be_bytes()); // matrix
        }
        mvhd.extend_from_slice(&[0u8; 24]); // pre-defined
        mvhd.extend_from_slice(&2u32.to_be_bytes()); // next track id
        mp4_box(b"moov", &mp4_box(b"mvhd", &mvhd))
    }

    /// Header of an `mdat` atom with a 64-bit size, as a file over 4 GiB
    /// must use.
    pub fn mdat_header(payload: u64) -> Vec<u8> {
        let mut out = 1u32.to_be_bytes().to_vec();
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(payload + 16).to_be_bytes());
        out
    }

    /// A whole video as bytes: `ftyp`, then `mdat` around `payload`, with the
    /// `moov` index before the data or (as cameras write it) after.
    pub fn file(payload: &[u8], moov_first: bool) -> Vec<u8> {
        let mut out = ftyp();
        if moov_first {
            out.extend(moov(VIDEO_CREATED_UNIX));
        }
        out.extend(mdat_header(payload.len() as u64));
        out.extend_from_slice(payload);
        if !moov_first {
            out.extend(moov(VIDEO_CREATED_UNIX));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::synthetic_video::{VIDEO_CREATED_UNIX, ftyp, mdat_header, moov};
    use super::*;
    use chrono::TimeZone;

    fn dt(year: i32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).unwrap()
    }

    /// A fixture as the extractor receives a normal image: whole, in memory.
    fn buffered(path: &str) -> MediaSourceInput {
        MediaSourceInput::Buffered(bytes::Bytes::from(
            std::fs::read(path).expect("read fixture"),
        ))
    }

    /// A video that exists only as its atoms: `head`, then `zeros` bytes
    /// that are never stored anywhere, then `tail`. Counts what is read, so
    /// a test can tell a parser that seeks from one that reads through.
    pub(crate) struct SparseVideo {
        head: Vec<u8>,
        zeros: u64,
        tail: Vec<u8>,
        pos: u64,
        pub(crate) read: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl SparseVideo {
        fn len(&self) -> u64 {
            self.head.len() as u64 + self.zeros + self.tail.len() as u64
        }
    }

    impl Read for SparseVideo {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let head = self.head.len() as u64;
            let tail_at = head + self.zeros;
            let mut n = 0usize;
            while n < buf.len() && self.pos < self.len() {
                buf[n] = if self.pos < head {
                    self.head[self.pos as usize]
                } else if self.pos < tail_at {
                    0
                } else {
                    self.tail[(self.pos - tail_at) as usize]
                };
                n += 1;
                self.pos += 1;
            }
            self.read
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            Ok(n)
        }
    }

    impl Seek for SparseVideo {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            use std::io::SeekFrom;
            let target = match to {
                SeekFrom::Start(n) => Some(n),
                SeekFrom::End(d) => self.len().checked_add_signed(d),
                SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            };
            self.pos = target.ok_or(std::io::ErrorKind::InvalidInput)?;
            Ok(self.pos)
        }
    }

    /// `moov_first` false is the shape a phone or a camera writes: the
    /// index is appended once recording stops, so it sits at the END.
    fn sparse_video(payload: u64, moov_first: bool) -> SparseVideo {
        let mut head = ftyp();
        let mut tail = Vec::new();
        if moov_first {
            head.extend(moov(VIDEO_CREATED_UNIX));
        } else {
            tail = moov(VIDEO_CREATED_UNIX);
        }
        head.extend(mdat_header(payload));
        SparseVideo {
            head,
            zeros: payload,
            tail,
            pos: 0,
            read: Default::default(),
        }
    }

    /// Most a probe of one video may read, whatever the video's size.
    const PROBE_READ_BOUND: u64 = 64 * 1024;

    /// A 12 GiB video costs a few kilobytes to date, with the index at the
    /// end (what cameras write) and at the start (what "fast start"
    /// re-muxing produces).
    ///
    /// Pins the property the upload path depends on. The metadata step used
    /// to copy the whole blob to `OXICLOUD_TEMP_DIR` before parsing it: 12
    /// GiB written to what is a RAM disk on many systems, to read one atom.
    /// It now hands the parser a seekable source over the blob store, which
    /// is only as cheap as the parser's own reading: if `nom-exif` (or a
    /// change to how we call it, e.g. `MediaSource::unseekable`) started
    /// reading through `mdat`, this fails on the byte count long before
    /// anyone uploads a real video.
    #[test]
    fn a_huge_video_is_probed_by_reading_a_few_kilobytes() {
        const TWELVE_GIB: u64 = 12 * 1024 * 1024 * 1024;
        for moov_first in [false, true] {
            let video = sparse_video(TWELVE_GIB, moov_first);
            let read = video.read.clone();
            assert_eq!(
                video_capture_date(video).map(|d| d.timestamp()),
                Some(VIDEO_CREATED_UNIX),
                "creation time not found (moov_first={moov_first})",
            );
            let read = read.load(std::sync::atomic::Ordering::Relaxed);
            assert!(
                read <= PROBE_READ_BOUND,
                "probing a 12 GiB video read {read} bytes (moov_first={moov_first})",
            );
        }
    }

    /// The same two shapes at a size a phone clip has, as real bytes: the
    /// small-file answer must be what it always was.
    #[test]
    fn a_small_video_gives_the_same_date_with_moov_at_either_end() {
        for moov_first in [false, true] {
            let bytes = synthetic_video::file(&vec![0u8; 300 * 1024], moov_first);
            assert_eq!(
                video_capture_date(std::io::Cursor::new(bytes)).map(|d| d.timestamp()),
                Some(VIDEO_CREATED_UNIX),
                "moov_first={moov_first}",
            );
        }
    }

    /// The whole extraction path, against a real EXIF-bearing JPEG.
    ///
    /// Every other test in this module feeds synthesised `ExifMetadata` /
    /// `NomExif` structs into `merge_image_metadata`, which pins the merge
    /// rules and nothing else: the parsers themselves, and the dispatch in
    /// `extract_blocking`, were never exercised by a test. That gap is why
    /// no suite noticed when a column rename left the Photos query
    /// selecting a column that no longer existed — the only thing that
    /// caught it was an API test asserting a status code.
    ///
    /// It is also the gap that matters most here, because the parse result
    /// is what the whole content-keying change moves around. A fixture with
    /// no EXIF proves a copy shares a row; it cannot prove the row holds
    /// the right values.
    ///
    /// The fixture is 752 bytes, generated by
    /// `scripts/helpers/make-exif-fixture.py`, which documents each value.
    /// Orientation 6 and a southern-hemisphere-free but non-round GPS pair
    /// are deliberate: 0, 1 and NULL are all values a bug could produce by
    /// accident.
    #[test]
    fn extracts_every_exif_fact_from_a_real_jpeg() {
        let meta = MediaMetadataService::extract_blocking(
            buffered("tests/fixtures/exif-sample.jpg"),
            "image/jpeg",
        )
        .expect("the fixture carries EXIF, so extraction must yield metadata");

        assert_eq!(
            meta.captured_at,
            Some(Utc.with_ymd_and_hms(2019, 7, 14, 10, 30, 0).unwrap()),
            "DateTimeOriginal",
        );
        assert_eq!(meta.camera_make.as_deref(), Some("OxiCloud"));
        assert_eq!(meta.camera_model.as_deref(), Some("TestCam A1"));
        assert_eq!(meta.orientation, Some(6), "rotate 90° CW");

        // 48° 2' 18" N, 4° 44' 3" W. Compared with a tolerance because the
        // value round-trips through EXIF rationals.
        let lat = meta.latitude.expect("GPS latitude");
        let lon = meta.longitude.expect("GPS longitude");
        assert!((lat - 48.038_333).abs() < 1e-4, "latitude was {lat}");
        assert!(
            (lon - -4.734_166).abs() < 1e-4,
            "longitude was {lon} — a sign error here puts the photo in Asia",
        );
    }

    /// A JPEG with no EXIF must yield `None`, not an empty row.
    ///
    /// The distinction is load-bearing: `extract_and_save` skips the upsert
    /// on `None`, so a `Some(empty)` would write a content row claiming the
    /// bytes make no date claim — indistinguishable, later, from a real
    /// extraction that found nothing, and enough to make a re-derive think
    /// the work was already done.
    #[test]
    fn a_jpeg_without_exif_yields_nothing_to_store() {
        assert!(
            MediaMetadataService::extract_blocking(
                buffered("tests/fixtures/dedup-test.jpg"),
                "image/jpeg"
            )
            .is_none()
        );
    }

    #[test]
    fn recovers_date_and_gps_when_kamadak_fails() {
        let nom = NomExif {
            captured_at: Some(dt(2024)),
            latitude: Some(40.5),
            longitude: Some(-74.0),
        };
        let m = merge_image_metadata(None, nom).expect("metadata when nom found GPS/date");
        assert_eq!(m.captured_at, Some(dt(2024)));
        assert_eq!(m.latitude, Some(40.5));
        assert_eq!(m.longitude, Some(-74.0));
    }

    #[test]
    fn fills_only_missing_gps_keeping_kamadak_coords() {
        let kamadak = ExifMetadata {
            latitude: Some(1.0),
            longitude: None,
            ..Default::default()
        };
        let nom = NomExif {
            latitude: Some(40.5),
            longitude: Some(-74.0),
            ..Default::default()
        };
        let m = merge_image_metadata(Some(kamadak), nom).unwrap();
        assert_eq!(m.latitude, Some(1.0)); // kamadak wins where present
        assert_eq!(m.longitude, Some(-74.0)); // gap filled from nom-exif
    }

    #[test]
    fn nom_date_upgrades_kamadak_date_but_keeps_it_when_nom_absent() {
        let with_nom = merge_image_metadata(
            Some(ExifMetadata {
                captured_at: Some(dt(2000)),
                ..Default::default()
            }),
            NomExif {
                captured_at: Some(dt(2024)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(with_nom.captured_at, Some(dt(2024)));

        let without_nom = merge_image_metadata(
            Some(ExifMetadata {
                captured_at: Some(dt(2000)),
                ..Default::default()
            }),
            NomExif::default(),
        )
        .unwrap();
        assert_eq!(without_nom.captured_at, Some(dt(2000)));
    }

    #[test]
    fn no_metadata_at_all_yields_none() {
        assert!(merge_image_metadata(None, NomExif::default()).is_none());
    }
}
