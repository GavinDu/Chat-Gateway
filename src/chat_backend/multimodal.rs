//! Narrow, gateway-owned multimodal content contract.
//!
//! This layer models only content forms with a concrete near-term consumer:
//! text, image input, and file input. Audio/video contracts live in their
//! separately tracked workstreams and are intentionally not speculated here.
use serde::{Deserialize, Serialize};
use std::fmt;

pub const MAX_INLINE_MEDIA_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_MEDIA_URL_BYTES: usize = 2048;
pub const MAX_FILENAME_BYTES: usize = 255;
pub const MAX_FILE_REFERENCE_BYTES: usize = 128;
pub const MAX_MEDIA_MIME_BYTES: usize = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    Auto,
    Low,
    High,
}

/// A source handle, not a promise that the gateway has fetched or authorized it.
/// Any future fetch/storage layer must apply its own ownership and SSRF controls.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MediaSource {
    HttpsUrl { url: String },
    Inline { bytes: Vec<u8> },
    GatewayFile { file_id: String },
}

impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpsUrl { .. } => f.write_str("HttpsUrl([redacted])"),
            Self::Inline { bytes } => write!(f, "Inline([redacted; {} bytes])", bytes.len()),
            Self::GatewayFile { .. } => f.write_str("GatewayFile([redacted])"),
        }
    }
}

#[non_exhaustive]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        source: MediaSource,
        mime_type: String,
        detail: ImageDetail,
    },
    File {
        source: MediaSource,
        mime_type: String,
        filename: String,
    },
}

impl fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text } => f.debug_struct("Text").field("bytes", &text.len()).finish(),
            Self::Image {
                source,
                mime_type,
                detail,
            } => f
                .debug_struct("Image")
                .field("source", source)
                .field("mime_type", mime_type)
                .field("detail", detail)
                .finish(),
            Self::File {
                source,
                mime_type,
                filename,
            } => f
                .debug_struct("File")
                .field("source", source)
                .field("mime_type", mime_type)
                .field("filename_bytes", &filename.len())
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentValidationError {
    EmptyText,
    InvalidMimeType,
    InvalidUrl,
    EmptyInlineMedia,
    InlineMediaTooLarge,
    InvalidFileReference,
    InvalidFilename,
    InvalidImageMimeType,
}

impl fmt::Display for ContentValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyText => "text content must not be empty",
            Self::InvalidMimeType => "media MIME type is invalid",
            Self::InvalidUrl => {
                "media URL must be an absolute HTTPS URL without credentials or fragment"
            }
            Self::EmptyInlineMedia => "inline media must not be empty",
            Self::InlineMediaTooLarge => "inline media exceeds the configured size limit",
            Self::InvalidFileReference => "gateway file reference is invalid",
            Self::InvalidFilename => "file name is invalid",
            Self::InvalidImageMimeType => "image content requires an image MIME type",
        })
    }
}

impl std::error::Error for ContentValidationError {}

impl MediaSource {
    pub fn validate(&self) -> Result<(), ContentValidationError> {
        match self {
            Self::HttpsUrl { url } => {
                let parsed =
                    url::Url::parse(url).map_err(|_| ContentValidationError::InvalidUrl)?;
                if url.len() > MAX_MEDIA_URL_BYTES
                    || parsed.scheme() != "https"
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err(ContentValidationError::InvalidUrl);
                }
            }
            Self::Inline { bytes } => {
                if bytes.is_empty() {
                    return Err(ContentValidationError::EmptyInlineMedia);
                }
                if bytes.len() > MAX_INLINE_MEDIA_BYTES {
                    return Err(ContentValidationError::InlineMediaTooLarge);
                }
            }
            Self::GatewayFile { file_id } => {
                if !(16..=MAX_FILE_REFERENCE_BYTES).contains(&file_id.len())
                    || !file_id.is_ascii()
                    || !file_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return Err(ContentValidationError::InvalidFileReference);
                }
            }
        }
        Ok(())
    }
}

fn valid_mime(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_MEDIA_MIME_BYTES || !value.is_ascii() {
        return false;
    }
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    let token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'
            })
    };
    token(kind) && token(subtype) && !subtype.contains('/')
}

impl ContentPart {
    pub fn modality(&self) -> Modality {
        match self {
            Self::Text { .. } => Modality::Text,
            Self::Image { .. } => Modality::Image,
            Self::File { .. } => Modality::File,
        }
    }

    pub fn validate(&self) -> Result<(), ContentValidationError> {
        match self {
            Self::Text { text } => {
                if text.is_empty() {
                    return Err(ContentValidationError::EmptyText);
                }
            }
            Self::Image {
                source, mime_type, ..
            } => {
                source.validate()?;
                if !valid_mime(mime_type) {
                    return Err(ContentValidationError::InvalidMimeType);
                }
                if !mime_type.starts_with("image/") {
                    return Err(ContentValidationError::InvalidImageMimeType);
                }
            }
            Self::File {
                source,
                mime_type,
                filename,
            } => {
                source.validate()?;
                if !valid_mime(mime_type) {
                    return Err(ContentValidationError::InvalidMimeType);
                }
                if filename.is_empty()
                    || filename.len() > MAX_FILENAME_BYTES
                    || filename.chars().any(char::is_control)
                    || filename.contains('/')
                    || filename.contains('\\')
                {
                    return Err(ContentValidationError::InvalidFilename);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentPart, ContentValidationError, ImageDetail, MediaSource, Modality};

    fn file_id() -> String {
        "file_0123456789abcdef".to_owned()
    }

    #[test]
    fn text_image_and_file_variants_round_trip_without_flattening() {
        let cases = [
            ContentPart::Text {
                text: "hello".into(),
            },
            ContentPart::Image {
                source: MediaSource::HttpsUrl {
                    url: "https://media.example/image.png".into(),
                },
                mime_type: "image/png".into(),
                detail: ImageDetail::High,
            },
            ContentPart::File {
                source: MediaSource::GatewayFile { file_id: file_id() },
                mime_type: "application/pdf".into(),
                filename: "report.pdf".into(),
            },
        ];
        for part in cases {
            let encoded = serde_json::to_vec(&part).unwrap();
            let decoded: ContentPart = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, part);
            decoded.validate().unwrap();
        }
    }

    #[test]
    fn modality_is_explicit_for_each_supported_content_variant() {
        assert_eq!(
            ContentPart::Text { text: "x".into() }.modality(),
            Modality::Text
        );
        assert_eq!(
            ContentPart::Image {
                source: MediaSource::Inline { bytes: vec![1] },
                mime_type: "image/png".into(),
                detail: ImageDetail::Auto,
            }
            .modality(),
            Modality::Image
        );
        assert_eq!(
            ContentPart::File {
                source: MediaSource::GatewayFile { file_id: file_id() },
                mime_type: "application/pdf".into(),
                filename: "x.pdf".into(),
            }
            .modality(),
            Modality::File
        );
    }

    #[test]
    fn source_validation_rejects_non_https_credentials_fragments_and_empty_inline() {
        for url in [
            "http://media.example/image.png",
            "https://user:pass@media.example/image.png",
            "https://media.example/image.png#fragment",
            "not a url",
        ] {
            assert_eq!(
                MediaSource::HttpsUrl { url: url.into() }.validate(),
                Err(ContentValidationError::InvalidUrl)
            );
        }
        assert_eq!(
            MediaSource::Inline { bytes: Vec::new() }.validate(),
            Err(ContentValidationError::EmptyInlineMedia)
        );
    }

    #[test]
    fn source_validation_enforces_inline_size_and_opaque_file_reference() {
        assert_eq!(
            MediaSource::Inline {
                bytes: vec![0; super::MAX_INLINE_MEDIA_BYTES + 1]
            }
            .validate(),
            Err(ContentValidationError::InlineMediaTooLarge)
        );
        for file_id in ["short", "contains/slash-123", "file_with spaces_123"] {
            assert_eq!(
                MediaSource::GatewayFile {
                    file_id: file_id.into()
                }
                .validate(),
                Err(ContentValidationError::InvalidFileReference)
            );
        }
        MediaSource::GatewayFile { file_id: file_id() }
            .validate()
            .unwrap();
    }

    #[test]
    fn image_and_file_metadata_are_validated() {
        let image = ContentPart::Image {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "application/pdf".into(),
            detail: ImageDetail::Low,
        };
        assert_eq!(
            image.validate(),
            Err(ContentValidationError::InvalidImageMimeType)
        );

        let file = ContentPart::File {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "bad mime".into(),
            filename: "report.pdf".into(),
        };
        assert_eq!(
            file.validate(),
            Err(ContentValidationError::InvalidMimeType)
        );

        let file = ContentPart::File {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "application/pdf".into(),
            filename: "../secret.pdf".into(),
        };
        assert_eq!(
            file.validate(),
            Err(ContentValidationError::InvalidFilename)
        );
    }

    #[test]
    fn diagnostics_redact_urls_payloads_file_ids_and_names() {
        let image = ContentPart::Image {
            source: MediaSource::HttpsUrl {
                url: "https://private.example/secret".into(),
            },
            mime_type: "image/png".into(),
            detail: ImageDetail::Auto,
        };
        let debug = format!("{image:?}");
        assert!(!debug.contains("private.example"));
        assert!(!debug.contains("/secret"));

        let file = ContentPart::File {
            source: MediaSource::GatewayFile { file_id: file_id() },
            mime_type: "application/pdf".into(),
            filename: "private-name.pdf".into(),
        };
        let debug = format!("{file:?}");
        assert!(!debug.contains("file_0123456789abcdef"));
        assert!(!debug.contains("private-name.pdf"));
    }
}
 | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    token(kind) && token(subtype) && !subtype.contains('/')
}

impl ContentPart {
    pub fn modality(&self) -> Modality {
        match self {
            Self::Text { .. } => Modality::Text,
            Self::Image { .. } => Modality::Image,
            Self::File { .. } => Modality::File,
        }
    }

    pub fn validate(&self) -> Result<(), ContentValidationError> {
        match self {
            Self::Text { text } => {
                if text.is_empty() {
                    return Err(ContentValidationError::EmptyText);
                }
            }
            Self::Image {
                source, mime_type, ..
            } => {
                source.validate()?;
                if !valid_mime(mime_type) {
                    return Err(ContentValidationError::InvalidMimeType);
                }
                if !mime_type.starts_with("image/") {
                    return Err(ContentValidationError::InvalidImageMimeType);
                }
            }
            Self::File {
                source,
                mime_type,
                filename,
            } => {
                source.validate()?;
                if !valid_mime(mime_type) {
                    return Err(ContentValidationError::InvalidMimeType);
                }
                if filename.is_empty()
                    || filename.len() > MAX_FILENAME_BYTES
                    || filename.chars().any(char::is_control)
                    || filename.contains('/')
                    || filename.contains('\\')
                {
                    return Err(ContentValidationError::InvalidFilename);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ContentPart, ContentValidationError, ImageDetail, MediaSource, Modality};

    fn file_id() -> String {
        "file_0123456789abcdef".to_owned()
    }

    #[test]
    fn text_image_and_file_variants_round_trip_without_flattening() {
        let cases = [
            ContentPart::Text {
                text: "hello".into(),
            },
            ContentPart::Image {
                source: MediaSource::HttpsUrl {
                    url: "https://media.example/image.png".into(),
                },
                mime_type: "image/png".into(),
                detail: ImageDetail::High,
            },
            ContentPart::File {
                source: MediaSource::GatewayFile { file_id: file_id() },
                mime_type: "application/pdf".into(),
                filename: "report.pdf".into(),
            },
        ];
        for part in cases {
            let encoded = serde_json::to_vec(&part).unwrap();
            let decoded: ContentPart = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, part);
            decoded.validate().unwrap();
        }
    }

    #[test]
    fn modality_is_explicit_for_each_supported_content_variant() {
        assert_eq!(
            ContentPart::Text { text: "x".into() }.modality(),
            Modality::Text
        );
        assert_eq!(
            ContentPart::Image {
                source: MediaSource::Inline { bytes: vec![1] },
                mime_type: "image/png".into(),
                detail: ImageDetail::Auto,
            }
            .modality(),
            Modality::Image
        );
        assert_eq!(
            ContentPart::File {
                source: MediaSource::GatewayFile { file_id: file_id() },
                mime_type: "application/pdf".into(),
                filename: "x.pdf".into(),
            }.modality(),
            Modality::File
        );
    }

    #[test]
    fn source_validation_rejects_non_https_credentials_fragments_and_empty_inline() {
        for url in [
            "http://media.example/image.png",
            "https://user:pass@media.example/image.png",
            "https://media.example/image.png#fragment",
            "not a url",
        ] {
            assert_eq!(
                MediaSource::HttpsUrl { url: url.into() }.validate(),
                Err(ContentValidationError::InvalidUrl)
            );
        }
        assert_eq!(
            MediaSource::Inline { bytes: Vec::new() }.validate(),
            Err(ContentValidationError::EmptyInlineMedia)
        );
    }

    #[test]
    fn source_validation_enforces_inline_size_and_opaque_file_reference() {
        assert_eq!(
            MediaSource::Inline {
                bytes: vec![0; super::MAX_INLINE_MEDIA_BYTES + 1]
            }
            .validate(),
            Err(ContentValidationError::InlineMediaTooLarge)
        );
        for file_id in ["short", "contains/slash-123", "file_with spaces_123"] {
            assert_eq!(
                MediaSource::GatewayFile {
                    file_id: file_id.into()
                }
                .validate(),
                Err(ContentValidationError::InvalidFileReference)
            );
        }
        MediaSource::GatewayFile { file_id: file_id() }
            .validate()
            .unwrap();
    }

    #[test]
    fn image_and_file_metadata_are_validated() {
        let image = ContentPart::Image {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "application/pdf".into(),
            detail: ImageDetail::Low,
        };
        assert_eq!(
            image.validate(),
            Err(ContentValidationError::InvalidImageMimeType)
        );

        let file = ContentPart::File {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "bad mime".into(),
            filename: "report.pdf".into(),
        };
        assert_eq!(file.validate(), Err(ContentValidationError::InvalidMimeType));

        let file = ContentPart::File {
            source: MediaSource::Inline { bytes: vec![1] },
            mime_type: "application/pdf".into(),
            filename: "../secret.pdf".into(),
        };
        assert_eq!(file.validate(), Err(ContentValidationError::InvalidFilename));
    }

    #[test]
    fn diagnostics_redact_urls_payloads_file_ids_and_names() {
        let image = ContentPart::Image {
            source: MediaSource::HttpsUrl {
                url: "https://private.example/secret".into(),
            },
            mime_type: "image/png".into(),
            detail: ImageDetail::Auto,
        };
        let debug = format!("{image:?}");
        assert!(!debug.contains("private.example"));
        assert!(!debug.contains("/secret"));

        let file = ContentPart::File {
            source: MediaSource::GatewayFile { file_id: file_id() },
            mime_type: "application/pdf".into(),
            filename: "private-name.pdf".into(),
        };
        let debug = format!("{file:?}");
        assert!(!debug.contains("file_0123456789abcdef"));
        assert!(!debug.contains("private-name.pdf"));
    }
}
