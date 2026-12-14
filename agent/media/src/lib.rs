//! 附件接入：原件落 artifact，按模型能力生成规范化表示。
//!
//! 图片与音频默认转 base64 块；文本类文档抽取 UTF-8 文本；视频与未知类型
//! 明确标记为不可视，不能只留下一个模型看不到的路径。

use agent_core::ContentPart;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct MediaCaps {
    pub image: bool,
    pub audio: bool,
    pub max_image_bytes: usize,
    pub max_audio_bytes: usize,
    pub max_text_bytes: usize,
    pub max_other_bytes: usize,
    pub max_video_bytes: usize,
}

impl Default for MediaCaps {
    fn default() -> Self {
        Self {
            image: true,
            audio: false,
            max_image_bytes: 4 * 1024 * 1024,
            max_audio_bytes: 4 * 1024 * 1024,
            max_text_bytes: 1024 * 1024,
            max_other_bytes: 1024 * 1024,
            max_video_bytes: 64 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub struct MediaError {
    message: String,
}

impl MediaError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MediaError {}

/// 附件存储。状态所有者是本 crate；目录由 `root` 指定。
pub struct MediaStore {
    root: PathBuf,
}

impl MediaStore {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// 接入一个附件。`name` 用于扩展名判断与显示；`media_type` 可覆盖推断。
    pub fn ingest(
        &self,
        name: &str,
        media_type: Option<&str>,
        bytes: &[u8],
        caps: &MediaCaps,
    ) -> Result<ContentPart, MediaError> {
        let clean_name = if name.trim().is_empty() {
            "attachment".to_owned()
        } else {
            name.trim().to_owned()
        };
        let ext = extension(&clean_name);
        let explicit = media_type.map(str::trim).filter(|mime| !mime.is_empty());
        let mime = explicit
            .map(str::to_owned)
            .unwrap_or_else(|| guess_mime(&ext));
        let kind = match explicit {
            Some(mime) => kind_from_mime(mime),
            None => kind_from_ext(&ext),
        };
        if bytes.is_empty() {
            return Err(MediaError::new("attachment is empty"));
        }
        let limit = match kind {
            Kind::Image => caps.max_image_bytes,
            Kind::Audio => caps.max_audio_bytes,
            Kind::Document => caps.max_text_bytes,
            Kind::Video => caps.max_video_bytes,
            Kind::Other => caps.max_other_bytes,
        };
        if bytes.len() > limit {
            return Err(MediaError::new(format!(
                "attachment is {} bytes, limit is {limit} bytes",
                bytes.len()
            )));
        }
        let artifact = self.store_original(&clean_name, &ext, bytes)?;
        Ok(match kind {
            Kind::Image => {
                if !caps.image {
                    ContentPart::Unsupported {
                        name: clean_name,
                        kind: "image".to_owned(),
                        reason: "configured model does not accept image input".to_owned(),
                        artifact,
                    }
                } else {
                    ContentPart::Image {
                        media_type: mime,
                        data: base64_encode(bytes),
                        artifact,
                    }
                }
            }
            Kind::Audio => {
                let supported_format =
                    matches!(mime.as_str(), "audio/wav" | "audio/mpeg" | "audio/mp3");
                if !caps.audio {
                    ContentPart::Unsupported {
                        name: clean_name,
                        kind: "audio".to_owned(),
                        reason:
                            "configured model does not accept audio input; transcript unavailable"
                                .to_owned(),
                        artifact,
                    }
                } else if !supported_format {
                    ContentPart::Unsupported {
                        name: clean_name,
                        kind: "audio".to_owned(),
                        reason: format!(
                            "audio format {mime} is not supported; use wav or mp3 or provide a transcript"
                        ),
                        artifact,
                    }
                } else {
                    ContentPart::Audio {
                        media_type: mime,
                        data: base64_encode(bytes),
                        artifact,
                    }
                }
            }
            Kind::Document => match String::from_utf8(bytes.to_vec()) {
                Ok(text) => {
                    let text = truncate_chars(&text, 200_000);
                    ContentPart::File {
                        name: clean_name,
                        text,
                        artifact,
                    }
                }
                Err(_) => ContentPart::Unsupported {
                    name: clean_name,
                    kind: "document".to_owned(),
                    reason: "document is not UTF-8 text; parser unavailable".to_owned(),
                    artifact,
                },
            },
            Kind::Video => ContentPart::Unsupported {
                name: clean_name,
                kind: "video".to_owned(),
                reason: "video is stored as artifact; keyframe extraction is not configured"
                    .to_owned(),
                artifact,
            },
            Kind::Other => ContentPart::Unsupported {
                name: clean_name,
                kind: "file".to_owned(),
                reason: format!("unsupported media type: {mime}"),
                artifact,
            },
        })
    }

    /// 从本地路径读入附件并接入。
    pub fn ingest_file(
        &self,
        path: &Path,
        media_type: Option<&str>,
        caps: &MediaCaps,
    ) -> Result<ContentPart, MediaError> {
        let metadata = fs::metadata(path)
            .map_err(|error| MediaError::new(format!("cannot read {}: {error}", path.display())))?;
        if !metadata.is_file() {
            return Err(MediaError::new(format!(
                "attachment is not a file: {}",
                path.display()
            )));
        }
        let max = caps
            .max_image_bytes
            .max(caps.max_audio_bytes)
            .max(caps.max_text_bytes)
            .max(caps.max_other_bytes)
            .max(caps.max_video_bytes);
        if metadata.len() > max as u64 {
            return Err(MediaError::new(format!(
                "attachment is {} bytes, limit is {max} bytes",
                metadata.len()
            )));
        }
        let bytes = fs::read(path)
            .map_err(|error| MediaError::new(format!("cannot read {}: {error}", path.display())))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment");
        self.ingest(name, media_type, &bytes, caps)
    }

    fn store_original(&self, name: &str, ext: &str, bytes: &[u8]) -> Result<String, MediaError> {
        let hash = fnv_hex(bytes);
        let suffix = if ext.is_empty() { "bin" } else { ext };
        let path = self.root.join(format!("{hash}.{suffix}"));
        if !path.exists() {
            fs::write(&path, bytes).map_err(|error| {
                MediaError::new(format!(
                    "cannot store attachment {name} at {}: {error}",
                    path.display()
                ))
            })?;
        }
        Ok(path.display().to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Image,
    Audio,
    Video,
    Document,
    Other,
}

fn extension(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_owned())
        .unwrap_or_default()
}

fn kind_from_mime(mime: &str) -> Kind {
    if mime.starts_with("image/") {
        Kind::Image
    } else if mime.starts_with("audio/") {
        Kind::Audio
    } else if mime.starts_with("video/") {
        Kind::Video
    } else if mime.starts_with("text/") || mime == "application/json" {
        Kind::Document
    } else {
        Kind::Other
    }
}

fn kind_from_ext(ext: &str) -> Kind {
    if matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp") {
        Kind::Image
    } else if matches!(ext, "mp3" | "wav" | "m4a" | "ogg" | "flac") {
        Kind::Audio
    } else if matches!(ext, "mp4" | "mov" | "webm" | "mkv" | "avi") {
        Kind::Video
    } else if matches!(
        ext,
        "txt"
            | "md"
            | "json"
            | "csv"
            | "log"
            | "toml"
            | "yaml"
            | "yml"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "html"
            | "xml"
            | "sql"
            | "sh"
    ) {
        Kind::Document
    } else {
        Kind::Other
    }
}

fn guess_mime(ext: &str) -> String {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "json" => "application/json",
        "md" | "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "toml" => "text/plain",
        "yaml" | "yml" => "text/yaml",
        _ => "application/octet-stream",
    }
    .to_owned()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("\n[attachment truncated]");
    out
}

fn fnv_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(first >> 2) as usize] as char);
        out.push(TABLE[(((first & 0b11) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((second & 0b1111) << 2) | (third >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(third & 0b111111) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("agent-media-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        MediaStore::open(&path).unwrap();
        path
    }

    #[test]
    fn image_is_base64_encoded_and_original_stored() {
        let root = root("image");
        let store = MediaStore::open(&root).unwrap();
        let bytes = [0x89u8, b'P', b'N', b'G'];
        let part = store
            .ingest("shot.png", None, &bytes, &MediaCaps::default())
            .unwrap();
        match part {
            ContentPart::Image {
                media_type,
                data,
                artifact,
            } => {
                assert_eq!(media_type, "image/png");
                assert_eq!(data, "iVBORw==");
                assert!(Path::new(&artifact).is_file());
                assert!(artifact.starts_with(root.to_str().unwrap()));
            }
            other => panic!("unexpected part: {other:?}"),
        }
    }

    #[test]
    fn image_without_capability_is_explicitly_unsupported() {
        let root = root("nocap");
        let store = MediaStore::open(&root).unwrap();
        let caps = MediaCaps {
            image: false,
            ..MediaCaps::default()
        };
        let part = store.ingest("a.jpg", None, b"abc", &caps).unwrap();
        match part {
            ContentPart::Unsupported {
                kind,
                reason,
                artifact,
                ..
            } => {
                assert_eq!(kind, "image");
                assert!(reason.contains("image"));
                assert!(Path::new(&artifact).is_file());
            }
            other => panic!("unexpected part: {other:?}"),
        }
    }

    #[test]
    fn text_document_is_extracted() {
        let root = root("doc");
        let store = MediaStore::open(&root).unwrap();
        let part = store
            .ingest("notes.md", None, b"# Title\nbody", &MediaCaps::default())
            .unwrap();
        match part {
            ContentPart::File { name, text, .. } => {
                assert_eq!(name, "notes.md");
                assert!(text.contains("# Title"));
            }
            other => panic!("unexpected part: {other:?}"),
        }
    }

    #[test]
    fn video_is_unsupported_not_silently_dropped() {
        let root = root("video");
        let store = MediaStore::open(&root).unwrap();
        let part = store
            .ingest("clip.mp4", None, b"xyz", &MediaCaps::default())
            .unwrap();
        match part {
            ContentPart::Unsupported { kind, reason, .. } => {
                assert_eq!(kind, "video");
                assert!(reason.contains("keyframe"));
            }
            other => panic!("unexpected part: {other:?}"),
        }
    }

    #[test]
    fn audio_respects_capability() {
        let root = root("audio");
        let store = MediaStore::open(&root).unwrap();
        let caps = MediaCaps {
            audio: true,
            ..MediaCaps::default()
        };
        match store.ingest("a.wav", None, b"RIFF", &caps).unwrap() {
            ContentPart::Audio {
                media_type, data, ..
            } => {
                assert_eq!(media_type, "audio/wav");
                assert!(!data.is_empty());
            }
            other => panic!("unexpected part: {other:?}"),
        }
        match store
            .ingest("a.wav", None, b"RIFF", &MediaCaps::default())
            .unwrap()
        {
            ContentPart::Unsupported { kind, .. } => assert_eq!(kind, "audio"),
            other => panic!("unexpected part: {other:?}"),
        }
    }

    #[test]
    fn unsupported_attachment_is_not_bounded_by_text_window_cap() {
        let root = root("other-cap");
        let store = MediaStore::open(&root).unwrap();
        let caps = MediaCaps {
            max_text_bytes: 4,
            ..MediaCaps::default()
        };
        let part = store
            .ingest("archive.bin", Some("application/zip"), &[0u8; 4096], &caps)
            .unwrap();
        assert!(matches!(part, ContentPart::Unsupported { .. }));
    }

    #[test]
    fn ingest_file_uses_other_limit() {
        let root = root("other-file");
        let store = MediaStore::open(&root).unwrap();
        let file = root.join("archive.bin");
        fs::write(&file, [0u8; 100]).unwrap();
        let caps = MediaCaps {
            max_image_bytes: 8,
            max_audio_bytes: 8,
            max_text_bytes: 4,
            max_video_bytes: 8,
            max_other_bytes: 4096,
            ..MediaCaps::default()
        };
        let part = store
            .ingest_file(&file, Some("application/zip"), &caps)
            .unwrap();
        assert!(matches!(part, ContentPart::Unsupported { .. }));
    }

    #[test]
    fn size_limit_rejects_before_storing() {
        let root = root("limit");
        let store = MediaStore::open(&root).unwrap();
        let caps = MediaCaps {
            max_text_bytes: 4,
            ..MediaCaps::default()
        };
        let error = store.ingest("a.txt", None, b"12345", &caps).unwrap_err();
        assert!(error.to_string().contains("limit"));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
}
