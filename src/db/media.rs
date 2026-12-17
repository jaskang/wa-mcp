use crate::config::MediaConfig;
use crate::db::SnapshotView;
use anyhow::{Context, Result, bail};
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use serde::Serialize;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

const MAX_COMPRESS_ATTEMPTS: usize = 8;
const MIN_JPEG_QUALITY: u8 = 35;
const MIN_IMAGE_DIMENSION: u32 = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaCacheStatus {
    Downloaded,
    ThumbnailOnly,
    NotDownloaded,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaSummary {
    pub media_type: String,
    pub cache_status: MediaCacheStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub can_fetch_image: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaInfo {
    pub message_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stanza_id: Option<String>,
    pub media_type: String,
    pub raw_message_type: i64,
    pub cache_status: MediaCacheStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_path: Option<String>,
    pub can_fetch_image: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub base64_data: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub bytes: usize,
    pub source_kind: &'static str,
    pub media_info: MediaInfo,
}

pub fn message_type_name(code: i64) -> &'static str {
    match code {
        0 => "text",
        1 => "image",
        2 => "video",
        3 => "audio",
        4 => "contact",
        5 => "location",
        6 => "system",
        7 => "link",
        8 => "document",
        10 => "call_or_system",
        11 => "gif",
        14 => "deleted",
        15 => "sticker",
        23 => "album_or_product",
        43 | 66 => "poll_or_event",
        _ => "other",
    }
}

pub fn is_media_message_type(code: i64) -> bool {
    matches!(code, 1 | 2 | 3 | 8 | 11 | 15)
}

pub fn is_visual_message_type(code: i64) -> bool {
    matches!(code, 1 | 2 | 7 | 11 | 15 | 23)
}

/// Safely resolve a relative path inside `<data_dir>/Message/` with strict canonicalization
/// to prevent path traversal outside the WhatsApp media container.
pub fn safe_resolve_media_path(data_dir: &Path, rel_path: Option<&str>) -> Option<PathBuf> {
    let raw = rel_path?.trim();
    if raw.is_empty() {
        return None;
    }
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return None;
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return None,
        }
    }

    let message_root = data_dir.join("Message");
    let canonical_root = std::fs::canonicalize(&message_root).ok()?;
    let candidate = message_root.join(rel);
    let canonical_target = std::fs::canonicalize(&candidate).ok()?;

    if canonical_target.starts_with(&canonical_root) && canonical_target.is_file() {
        Some(canonical_target)
    } else {
        None
    }
}

pub fn classify_media_cache(
    data_dir: &Path,
    local_rel: Option<&str>,
    thumb_rel: Option<&str>,
) -> (MediaCacheStatus, Option<PathBuf>, Option<PathBuf>) {
    let local = safe_resolve_media_path(data_dir, local_rel);
    let thumb = safe_resolve_media_path(data_dir, thumb_rel);
    let status = if local.is_some() {
        MediaCacheStatus::Downloaded
    } else if thumb.is_some() {
        MediaCacheStatus::ThumbnailOnly
    } else {
        MediaCacheStatus::NotDownloaded
    };
    (status, local, thumb)
}

pub fn infer_mime_type(path: Option<&Path>, raw_msg_type: i64) -> Option<String> {
    if let Some(p) = path
        && let Some(ext) = p.extension().and_then(|e| e.to_str())
    {
        let mime = match ext.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" | "thumb" | "mmsthumb" => "image/jpeg",
            "png" => "image/png",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "mp4" | "m4v" => "video/mp4",
            "mov" => "video/quicktime",
            "opus" | "ogg" => "audio/ogg",
            "m4a" | "aac" => "audio/mp4",
            "mp3" => "audio/mpeg",
            "pdf" => "application/pdf",
            "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "csv" => "text/csv",
            "txt" | "md" => "text/plain",
            _ => "",
        };
        if !mime.is_empty() {
            return Some(mime.to_string());
        }
    }
    match raw_msg_type {
        1 => Some("image/jpeg".to_string()),
        2 => Some("video/mp4".to_string()),
        3 => Some("audio/ogg".to_string()),
        15 => Some("image/webp".to_string()),
        _ => None,
    }
}

pub fn build_media_summary(
    data_dir: &Path,
    raw_msg_type: i64,
    local_rel: Option<&str>,
    thumb_rel: Option<&str>,
    file_size: Option<i64>,
    title: Option<String>,
) -> Option<MediaSummary> {
    let (status, local_path, thumb_path) = classify_media_cache(data_dir, local_rel, thumb_rel);
    let has_any_file = local_path.is_some() || thumb_path.is_some();

    if !is_media_message_type(raw_msg_type) && !has_any_file {
        return None;
    }

    let can_fetch_image = match raw_msg_type {
        1 | 11 | 15 => has_any_file,
        2 | 7 | 23 => thumb_path.is_some(),
        _ => false,
    };

    Some(MediaSummary {
        media_type: message_type_name(raw_msg_type).to_string(),
        cache_status: status,
        file_size: file_size.filter(|&s| s > 0),
        title: title.filter(|s| !s.trim().is_empty()),
        can_fetch_image,
    })
}

pub fn get_media_info(view: &SnapshotView, message_id: i64) -> Result<MediaInfo> {
    let sql = "SELECT m.Z_PK, m.ZCHATSESSION, m.ZSTANZAID, m.ZMESSAGETYPE, mi.ZFILESIZE, mi.ZMOVIEDURATION, \
                      mi.ZTITLE, mi.ZMEDIALOCALPATH, COALESCE(NULLIF(mi.ZXMPPTHUMBPATH, ''), mi.ZTHUMBNAILLOCALPATH) \
               FROM ZWAMESSAGE m \
               JOIN ZWACHATSESSION s ON m.ZCHATSESSION = s.Z_PK \
               LEFT JOIN ZWAMEDIAITEM mi ON m.ZMEDIAITEM = mi.Z_PK \
               WHERE m.Z_PK = ?1 \
                 AND s.ZSESSIONTYPE IN (0, 1) \
                 AND COALESCE(s.ZREMOVED, 0) = 0 \
                 AND COALESCE(s.ZHIDDEN, 0) = 0";

    let row = view.chat.query_row(sql, [message_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<String>>(8)?,
        ))
    });

    let (pk, chat_pk, stanza_id, raw_type, file_size, duration, title, local_rel, thumb_rel) =
        match row {
            Ok(v) => v,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                bail!("Accessible message not found for message_id={message_id}");
            }
            Err(e) => return Err(e).context("Failed to query media info"),
        };

    if !view.access_policy.is_pk_allowed(chat_pk) {
        bail!("Accessible message not found for message_id={message_id}");
    }

    let (status, local_path, thumb_path) =
        classify_media_cache(view.data_dir, local_rel.as_deref(), thumb_rel.as_deref());

    let can_fetch_image = match raw_type {
        1 | 11 | 15 => local_path.is_some() || thumb_path.is_some(),
        2 | 7 | 23 => thumb_path.is_some(),
        _ => false,
    };

    let hint = match status {
        MediaCacheStatus::Downloaded => None,
        MediaCacheStatus::ThumbnailOnly => Some(
            "Full media file is not downloaded locally yet; only a low-res thumbnail is cached. Open the chat in WhatsApp Desktop on macOS to download the full file."
                .to_string(),
        ),
        MediaCacheStatus::NotDownloaded => Some(
            "Media file is not cached locally on macOS. Open the message in WhatsApp Desktop to download it."
                .to_string(),
        ),
    };

    Ok(MediaInfo {
        message_id: pk,
        stanza_id,
        media_type: message_type_name(raw_type).to_string(),
        raw_message_type: raw_type,
        cache_status: status,
        file_size: file_size.filter(|&s| s > 0),
        duration_seconds: duration.filter(|&d| d > 0),
        title: title.filter(|s| !s.trim().is_empty()),
        mime_type: infer_mime_type(local_path.as_deref().or(thumb_path.as_deref()), raw_type),
        local_path: local_path.map(|p| p.display().to_string()),
        thumbnail_path: thumb_path.map(|p| p.display().to_string()),
        can_fetch_image,
        hint,
    })
}

pub fn get_image(
    view: &SnapshotView,
    message_id: i64,
    media_cfg: &MediaConfig,
    allow_thumbnail_fallback: bool,
    max_dimension_override: Option<u32>,
) -> Result<EncodedImage> {
    let info = get_media_info(view, message_id)?;

    let is_image_like = matches!(info.raw_message_type, 1 | 11 | 15);
    let (target_path, source_kind) = if is_image_like {
        if let Some(ref lp) = info.local_path {
            (PathBuf::from(lp), "original")
        } else if allow_thumbnail_fallback {
            if let Some(ref tp) = info.thumbnail_path {
                (PathBuf::from(tp), "thumbnail")
            } else {
                bail!(
                    "Image for message_id={message_id} is not downloaded locally (status: {:?}). Open it in WhatsApp Desktop to download it.",
                    info.cache_status
                );
            }
        } else {
            bail!(
                "Original image for message_id={message_id} is not downloaded locally (status: {:?}). Set allow_thumbnail_fallback=true or open it in WhatsApp Desktop.",
                info.cache_status
            );
        }
    } else if is_visual_message_type(info.raw_message_type) {
        if let Some(ref tp) = info.thumbnail_path {
            (PathBuf::from(tp), "thumbnail")
        } else {
            bail!(
                "Message {message_id} (type={}) has no cached image thumbnail locally.",
                info.media_type
            );
        }
    } else {
        bail!(
            "Message {message_id} (type={}) is not an image or visual media item.",
            info.media_type
        );
    };

    let dyn_img = decode_limited(&target_path, media_cfg.max_raw_image_bytes)?;

    let original_width = dyn_img.width();
    let original_height = dyn_img.height();

    let max_dim = max_dimension_override
        .unwrap_or(media_cfg.max_image_dimension)
        .clamp(MIN_IMAGE_DIMENSION, 2048);

    let initial_img = if original_width > max_dim || original_height > max_dim {
        dyn_img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        dyn_img
    };

    let (final_img, encoded) = compress_image_within_budget(
        initial_img,
        media_cfg.jpeg_quality,
        media_cfg.max_image_bytes,
    )?;

    let b64 = base64::engine::general_purpose::STANDARD.encode(&encoded);
    Ok(EncodedImage {
        base64_data: b64,
        mime_type: "image/jpeg".to_string(),
        width: final_img.width(),
        height: final_img.height(),
        original_width,
        original_height,
        bytes: encoded.len(),
        source_kind,
        media_info: info,
    })
}

fn decode_limited(path: &Path, max_bytes: usize) -> Result<DynamicImage> {
    const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;
    const MAX_PIXELS: u64 = 32_000_000;
    let file = std::fs::File::open(path).context("Failed to open cached image")?;
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        bail!("Raw image exceeds configured max_raw_image_bytes ({max_bytes} bytes)");
    }

    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .context("Failed to open image decoder within limits")?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS || decoder.total_bytes() > MAX_DECODE_BYTES {
        bail!("Decoded image exceeds pixel or memory limits ({w}x{h})");
    }
    DynamicImage::from_decoder(decoder).context("Failed to decode cached image")
}

/// Deterministically compress and downscale an image until it fits within `max_bytes`,
/// bounding attempts and checking both width and height so the loop is guaranteed to terminate.
pub fn compress_image_within_budget(
    mut img: image::DynamicImage,
    initial_quality: u8,
    max_bytes: usize,
) -> Result<(image::DynamicImage, Vec<u8>)> {
    let mut quality = initial_quality.clamp(MIN_JPEG_QUALITY, 98);
    let mut encoded = encode_jpeg(&img, quality)?;

    for _attempt in 0..MAX_COMPRESS_ATTEMPTS {
        if encoded.len() <= max_bytes {
            return Ok((img, encoded));
        }

        let max_side = img.width().max(img.height());
        let can_lower_quality = quality > MIN_JPEG_QUALITY;
        let can_shrink = max_side > MIN_IMAGE_DIMENSION;

        if !can_lower_quality && !can_shrink {
            break;
        }

        if can_lower_quality && quality > 50 {
            quality = quality.saturating_sub(15).max(MIN_JPEG_QUALITY);
        } else if can_shrink {
            let next_max = ((max_side * 3) / 4).max(MIN_IMAGE_DIMENSION);
            let next_max = if next_max == max_side {
                MIN_IMAGE_DIMENSION
            } else {
                next_max
            };
            img = img.resize(next_max, next_max, FilterType::Triangle);
            if can_lower_quality {
                quality = quality.saturating_sub(10).max(MIN_JPEG_QUALITY);
            }
        } else {
            quality = MIN_JPEG_QUALITY;
        }

        encoded = encode_jpeg(&img, quality)?;
    }

    if encoded.len() <= max_bytes {
        Ok((img, encoded))
    } else {
        bail!(
            "Encoded image ({} bytes at {}x{}, quality={}) still exceeds configured max_image_bytes ({} bytes)",
            encoded.len(),
            img.width(),
            img.height(),
            quality,
            max_bytes
        )
    }
}

fn encode_jpeg(img: &image::DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&rgb)
        .context("Failed to JPEG-encode image")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgb, RgbImage};
    use tempfile::TempDir;

    #[test]
    fn decode_bounds_input_and_checks_dimensions_before_pixel_allocation() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("preview.gif");
        // A GIF logical screen of 8000 x 5000 pixels, with no frame data.
        let bytes = b"GIF89a\x40\x1f\x88\x13\x00\x00\x00\x3b";
        std::fs::write(&path, bytes).unwrap();
        let raw = decode_limited(&path, bytes.len() - 1).unwrap_err();
        assert!(raw.to_string().contains("max_raw_image_bytes"));
        let err = decode_limited(&path, bytes.len()).unwrap_err();
        assert!(err.to_string().contains("limits"), "{err:#}");
    }

    #[test]
    fn safe_resolve_rejects_traversal_and_accepts_valid_media() {
        let dir = TempDir::new().unwrap();
        let media_file = dir.path().join("Message/Media/chat1/photo.jpg");
        std::fs::create_dir_all(media_file.parent().unwrap()).unwrap();
        std::fs::write(&media_file, b"fakejpg").unwrap();

        let outside = dir.path().join("ChatStorage.sqlite");
        std::fs::write(&outside, b"secret").unwrap();

        assert!(safe_resolve_media_path(dir.path(), Some("Media/chat1/photo.jpg")).is_some());
        assert!(safe_resolve_media_path(dir.path(), Some("../ChatStorage.sqlite")).is_none());
        assert!(safe_resolve_media_path(dir.path(), Some("/etc/passwd")).is_none());
        assert!(safe_resolve_media_path(dir.path(), Some("")).is_none());
    }

    #[test]
    fn compress_loop_always_terminates_and_errors_when_budget_impossible() {
        // High-entropy noise image (tall portrait 400x1600) with impossible 500-byte cap and default quality 82
        let mut raw = RgbImage::new(400, 1600);
        let mut state: u32 = 0x1234_5678;
        for px in raw.pixels_mut() {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let r = (state >> 16) as u8;
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let g = (state >> 16) as u8;
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let b = (state >> 16) as u8;
            *px = Rgb([r, g, b]);
        }
        let img = DynamicImage::ImageRgb8(raw);

        // Must terminate cleanly with Err rather than looping forever
        let err = compress_image_within_budget(img.clone(), 82, 500).unwrap_err();
        assert!(err.to_string().contains("max_image_bytes"));

        // With a realistic cap, tall portrait shrinks by height too and succeeds
        let (out_img, bytes) = compress_image_within_budget(img, 82, 30_000).unwrap();
        assert!(bytes.len() <= 30_000);
        assert!(out_img.height() < 1600);
    }
}
