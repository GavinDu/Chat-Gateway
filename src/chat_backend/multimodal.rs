//! Typed, gateway-owned multimodal contracts.
//!
//! These types deliberately do not change the persisted text transcript or
//! advertise media support to browser providers. Callers must validate every
//! part and route only against an explicit, provider/model-scoped profile.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

pub const MAX_INLINE_MEDIA_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_VIDEO_FRAMES: usize = 120;
pub const MAX_FILENAME_BYTES: usize = 255;
pub const MAX_FILE_REFERENCE_BYTES: usize = 128;
pub const MAX_MEDIA_MIME_BYTES: usize = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    Auto,
    Low,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTask {
    Transcription,
    Translation,
    Perception,
    SpeechGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Pcm16,
    Pcm24,
    Wav,
    Mp3,
    Flac,
    Ogg,
    Aac,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MediaSource {
    HttpsUrl { url: String },
    Inline { bytes: Vec<u8> },
    GatewayFile { file_id: String },
}

// Media sources contain potentially sensitive URLs and payload bytes. Keep
// Debug safe so an accidental diagnostic cannot dump media or private URLs.
impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpsUrl { .. } => f.write_str("HttpsUrl([redacted])"),
            Self::Inline { bytes } => write!(f, "Inline([redacted; {} bytes])", bytes.len()),
            Self::GatewayFile { .. } => f.write_str("GatewayFile([redacted])"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    Image { source: MediaSource, mime_type: String, detail: ImageDetail },
    Audio { source: MediaSource, mime_type: String, task: AudioTask, format: AudioFormat },
    Video { frames: Vec<VideoFrame> },
    File { source: MediaSource, mime_type: String, filename: String },
}

impl fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text } => f.debug_struct("Text").field("bytes", &text.len()).finish(),
            Self::Image { source, mime_type, detail } => f.debug_struct("Image")
                .field("source", source).field("mime_type", mime_type).field("detail", detail).finish(),
            Self::Audio { source, mime_type, task, format } => f.debug_struct("Audio")
                .field("source", source).field("mime_type", mime_type).field("task", task).field("format", format).finish(),
            Self::Video { frames } => f.debug_struct("Video").field("frame_count", &frames.len()).finish(),
            Self::File { source, mime_type, filename } => f.debug_struct("File")
                .field("source", source).field("mime_type", mime_type)
                .field("filename_bytes", &filename.len()).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrame {
    pub timestamp_ms: u64,
    pub source: MediaSource,
    pub mime_type: String,
}

impl fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoFrame")
            .field("timestamp_ms", &self.timestamp_ms)
            .field("source", &self.source)
            .field("mime_type", &self.mime_type)
            .finish()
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
    InvalidAudioMimeType,
    AudioMimeMismatch,
    InvalidVideoMimeType,
    EmptyVideo,
    TooManyVideoFrames,
    NonMonotonicVideoTimestamps,
}

impl fmt::Display for ContentValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyText => "text content must not be empty",
            Self::InvalidMimeType => "media MIME type is invalid",
            Self::InvalidUrl => "media URL must be an absolute HTTPS URL without credentials or fragment",
            Self::EmptyInlineMedia => "inline media must not be empty",
            Self::InlineMediaTooLarge => "inline media exceeds the configured size limit",
            Self::InvalidFileReference => "gateway file reference is invalid",
            Self::InvalidFilename => "file name is invalid",
            Self::InvalidImageMimeType => "image content requires an image MIME type",
            Self::InvalidAudioMimeType => "audio content requires an audio MIME type",
            Self::AudioMimeMismatch => "audio MIME type does not match the declared audio format",
            Self::InvalidVideoMimeType => "video frames require an image MIME type",
            Self::EmptyVideo => "video must contain at least one frame",
            Self::TooManyVideoFrames => "video exceeds the frame count limit",
            Self::NonMonotonicVideoTimestamps => "video frame timestamps must be strictly increasing",
        })
    }
}

impl std::error::Error for ContentValidationError {}

impl MediaSource {
    pub fn validate(&self) -> Result<(), ContentValidationError> {
        match self {
            Self::HttpsUrl { url } => {
                let parsed = url::Url::parse(url).map_err(|_| ContentValidationError::InvalidUrl)?;
                if parsed.scheme() != "https"
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                    || url.len() > 2048
                {
                    return Err(ContentValidationError::InvalidUrl);
                }
            }
            Self::Inline { bytes } => {
                if bytes.is_empty() { return Err(ContentValidationError::EmptyInlineMedia); }
                if bytes.len() > MAX_INLINE_MEDIA_BYTES { return Err(ContentValidationError::InlineMediaTooLarge); }
            }
            Self::GatewayFile { file_id } => {
                if !(16..=MAX_FILE_REFERENCE_BYTES).contains(&file_id.len())
                    || !file_id.is_ascii()
                    || !file_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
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
    let Some((kind, subtype)) = value.split_once('/') else { return false; };
    let token = |s: &str| !s.is_empty() && s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-')
    });
    token(kind) && token(subtype) && !subtype.contains('/')
}

impl ContentPart {
    pub fn modality(&self) -> Modality {
        match self {
            Self::Text { .. } => Modality::Text,
            Self::Image { .. } => Modality::Image,
            Self::Audio { .. } => Modality::Audio,
            Self::Video { .. } => Modality::Video,
            Self::File { .. } => Modality::File,
        }
    }

    pub fn validate(&self) -> Result<(), ContentValidationError> {
        match self {
            Self::Text { text } => {
                if text.is_empty() { return Err(ContentValidationError::EmptyText); }
            }
            Self::Image { source, mime_type, .. } => {
                source.validate()?;
                if !valid_mime(mime_type) { return Err(ContentValidationError::InvalidMimeType); }
                if !mime_type.starts_with("image/") { return Err(ContentValidationError::InvalidImageMimeType); }
            }
            Self::Audio { source, mime_type, format, .. } => {
                source.validate()?;
                if !valid_mime(mime_type) { return Err(ContentValidationError::InvalidMimeType); }
                if !mime_type.starts_with("audio/") { return Err(ContentValidationError::InvalidAudioMimeType); }
                let format_matches = match format {
                    AudioFormat::Pcm16 | AudioFormat::Pcm24 => matches!(mime_type.as_str(), "audio/pcm" | "audio/L16"),
                    AudioFormat::Wav => matches!(mime_type.as_str(), "audio/wav" | "audio/x-wav"),
                    AudioFormat::Mp3 => matches!(mime_type.as_str(), "audio/mpeg" | "audio/mp3"),
                    AudioFormat::Flac => mime_type == "audio/flac",
                    AudioFormat::Ogg => mime_type == "audio/ogg",
                    AudioFormat::Aac => matches!(mime_type.as_str(), "audio/aac" | "audio/mp4"),
                };
                if !format_matches { return Err(ContentValidationError::AudioMimeMismatch); }
            }
            Self::Video { frames } => {
                if frames.is_empty() { return Err(ContentValidationError::EmptyVideo); }
                if frames.len() > MAX_VIDEO_FRAMES { return Err(ContentValidationError::TooManyVideoFrames); }
                let mut previous = None;
                for frame in frames {
                    frame.source.validate()?;
                    if !valid_mime(&frame.mime_type) { return Err(ContentValidationError::InvalidMimeType); }
                    if !frame.mime_type.starts_with("image/") { return Err(ContentValidationError::InvalidVideoMimeType); }
                    if previous.is_some_and(|value| frame.timestamp_ms <= value) {
                        return Err(ContentValidationError::NonMonotonicVideoTimestamps);
                    }
                    previous = Some(frame.timestamp_ms);
                }
            }
            Self::File { source, mime_type, filename } => {
                source.validate()?;
                if !valid_mime(mime_type) { return Err(ContentValidationError::InvalidMimeType); }
                if filename.is_empty() || filename.len() > MAX_FILENAME_BYTES
                    || filename.chars().any(char::is_control)
                    || filename.contains('/') || filename.contains('\\')
                {
                    return Err(ContentValidationError::InvalidFilename);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityEvidence {
    NotTested,
    Unsupported,
    FixtureTested,
    LiveVerified,
}

/// Input and output capability sets are intentionally independent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
    pub input_mime_types: BTreeSet<String>,
    pub output_mime_types: BTreeSet<String>,
    pub streaming: bool,
    pub realtime: bool,
    pub tools: bool,
    pub structured_output: bool,
    pub max_input_bytes: Option<usize>,
    pub max_output_bytes: Option<usize>,
    pub context_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            input: BTreeSet::new(),
            output: BTreeSet::new(),
            input_mime_types: BTreeSet::new(),
            output_mime_types: BTreeSet::new(),
            streaming: false,
            realtime: false,
            tools: false,
            structured_output: false,
            max_input_bytes: None,
            max_output_bytes: None,
            context_tokens: None,
            output_tokens: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapabilityRequirements {
    pub input: BTreeSet<Modality>,
    pub output: BTreeSet<Modality>,
    pub input_mime_types: BTreeSet<String>,
    pub output_mime_types: BTreeSet<String>,
    pub streaming: bool,
    pub realtime: bool,
    pub tools: bool,
    pub structured_output: bool,
    pub input_bytes: Option<usize>,
    pub output_bytes: Option<usize>,
    pub context_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
}

impl ProviderCapabilities {
    pub fn text_only(streaming: bool) -> Self {
        Self {
            input: BTreeSet::from([Modality::Text]),
            output: BTreeSet::from([Modality::Text]),
            streaming,
            ..Self::default()
        }
    }

    pub fn supports_input(&self, modality: Modality) -> bool {
        self.input.contains(&modality)
    }

    pub fn supports_output(&self, modality: Modality) -> bool {
        self.output.contains(&modality)
    }
}

/// Exact provider and model key. No wildcard or model-name substring matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityProfile {
    pub provider: String,
    pub model: String,
    pub evidence: CapabilityEvidence,
    pub capabilities: ProviderCapabilities,
}

impl CapabilityProfile {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        evidence: CapabilityEvidence,
        capabilities: ProviderCapabilities,
    ) -> Option<Self> {
        let provider = provider.into();
        let model = model.into();
        if provider.is_empty() || model.is_empty()
            || provider.len() > 64 || model.len() > 256
            || !provider.is_ascii() || !provider.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || model == "*" || model.chars().any(char::is_control)
            || (matches!(evidence, CapabilityEvidence::NotTested | CapabilityEvidence::Unsupported)
                && (!capabilities.input.is_empty() || !capabilities.output.is_empty()
                    || !capabilities.input_mime_types.is_empty() || !capabilities.output_mime_types.is_empty()
                    || capabilities.streaming || capabilities.realtime || capabilities.tools
                    || capabilities.structured_output))
        {
            return None;
        }
        Some(Self { provider, model, evidence, capabilities })
    }

    pub fn is_eligible_for(&self, required: &CapabilityRequirements) -> bool {
        if !matches!(self.evidence, CapabilityEvidence::FixtureTested | CapabilityEvidence::LiveVerified) {
            return false;
        }
        let capabilities = &self.capabilities;
        required.input.is_subset(&capabilities.input)
            && required.output.is_subset(&capabilities.output)
            && required.input_mime_types.is_subset(&capabilities.input_mime_types)
            && required.output_mime_types.is_subset(&capabilities.output_mime_types)
            && (!required.streaming || capabilities.streaming)
            && (!required.realtime || capabilities.realtime)
            && (!required.tools || capabilities.tools)
            && (!required.structured_output || capabilities.structured_output)
            && required.input_bytes.is_none_or(|value| capabilities.max_input_bytes.is_some_and(|limit| value <= limit))
            && required.output_bytes.is_none_or(|value| capabilities.max_output_bytes.is_some_and(|limit| value <= limit))
            && required.context_tokens.is_none_or(|value| capabilities.context_tokens.is_some_and(|limit| value <= limit))
            && required.output_tokens.is_none_or(|value| capabilities.output_tokens.is_some_and(|limit| value <= limit))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatOutputEvent {
    TextDelta { text: String },
    Image { source: MediaSource, mime_type: String },
    AudioChunk { source: MediaSource, mime_type: String, format: AudioFormat },
    Transcript { text: String, task: AudioTask },
    VideoFrame { frame: VideoFrame },
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencedChatEvent {
    pub sequence: u64,
    pub event: ChatOutputEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventSequenceError {
    NonIncreasingSequence,
    EventAfterTerminal,
}

pub fn validate_event_sequence(events: &[SequencedChatEvent]) -> Result<(), EventSequenceError> {
    let mut previous = None;
    let mut terminal = false;
    for item in events {
        if terminal { return Err(EventSequenceError::EventAfterTerminal); }
        if previous.is_some_and(|value| item.sequence <= value) {
            return Err(EventSequenceError::NonIncreasingSequence);
        }
        terminal = matches!(&item.event, ChatOutputEvent::Completed | ChatOutputEvent::Cancelled);
        previous = Some(item.sequence);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> String { "file_reference_123".to_owned() }

    #[test]
    fn every_content_variant_round_trips_without_flattening_modality() {
        let parts = vec![
            ContentPart::Text { text: "hello".into() },
            ContentPart::Image { source: MediaSource::GatewayFile { file_id: id() }, mime_type: "image/png".into(), detail: ImageDetail::High },
            ContentPart::Audio { source: MediaSource::Inline { bytes: vec![1, 2, 3] }, mime_type: "audio/wav".into(), task: AudioTask::Transcription, format: AudioFormat::Wav },
            ContentPart::Video { frames: vec![VideoFrame { timestamp_ms: 10, source: MediaSource::HttpsUrl { url: "https://media.example/frame.png".into() }, mime_type: "image/png".into() }] },
            ContentPart::File { source: MediaSource::GatewayFile { file_id: id() }, mime_type: "application/pdf".into(), filename: "report.pdf".into() },
        ];
        let json = serde_json::to_string(&parts).unwrap();
        let decoded: Vec<ContentPart> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, parts);
        assert_eq!(decoded.iter().map(ContentPart::modality).collect::<Vec<_>>(), vec![Modality::Text, Modality::Image, Modality::Audio, Modality::Video, Modality::File]);
        assert!(decoded.iter().all(|part| part.validate().is_ok()));
    }

    #[test]
    fn media_source_validation_rejects_http_credentials_and_oversize_inline_data() {
        for url in ["http://media.example/a.png", "https://user:secret@media.example/a.png", "https://media.example/a.png#fragment"] {
            assert_eq!(MediaSource::HttpsUrl { url: url.into() }.validate(), Err(ContentValidationError::InvalidUrl));
        }
        assert_eq!(MediaSource::Inline { bytes: vec![] }.validate(), Err(ContentValidationError::EmptyInlineMedia));
        assert_eq!(MediaSource::Inline { bytes: vec![0; MAX_INLINE_MEDIA_BYTES + 1] }.validate(), Err(ContentValidationError::InlineMediaTooLarge));
    }

    #[test]
    fn content_validation_rejects_mime_mismatch_file_traversal_and_bad_video_order() {
        let image = ContentPart::Image { source: MediaSource::Inline { bytes: vec![1] }, mime_type: "audio/wav".into(), detail: ImageDetail::Auto };
        assert_eq!(image.validate(), Err(ContentValidationError::InvalidImageMimeType));
        let audio = ContentPart::Audio { source: MediaSource::Inline { bytes: vec![1] }, mime_type: "audio/wav".into(), task: AudioTask::Transcription, format: AudioFormat::Mp3 };
        assert_eq!(audio.validate(), Err(ContentValidationError::AudioMimeMismatch));
        let file = ContentPart::File { source: MediaSource::Inline { bytes: vec![1] }, mime_type: "application/pdf".into(), filename: "../secret.pdf".into() };
        assert_eq!(file.validate(), Err(ContentValidationError::InvalidFilename));
        let video = ContentPart::Video { frames: vec![
            VideoFrame { timestamp_ms: 20, source: MediaSource::Inline { bytes: vec![1] }, mime_type: "image/png".into() },
            VideoFrame { timestamp_ms: 20, source: MediaSource::Inline { bytes: vec![2] }, mime_type: "image/png".into() },
        ]};
        assert_eq!(video.validate(), Err(ContentValidationError::NonMonotonicVideoTimestamps));
    }

    #[test]
    fn capabilities_separate_input_output_and_default_to_no_support() {
        let none = ProviderCapabilities::default();
        assert!(!none.supports_input(Modality::Text));
        assert!(!none.supports_output(Modality::Text));
        let text = ProviderCapabilities::text_only(true);
        assert!(text.supports_input(Modality::Text));
        assert!(text.supports_output(Modality::Text));
        assert!(!text.supports_input(Modality::Image));
        assert!(!text.supports_output(Modality::Image));
        assert!(CapabilityProfile::new("chatgpt", "gpt-unknown", CapabilityEvidence::NotTested, text).is_some());
        assert!(CapabilityProfile::new("chatgpt", "*", CapabilityEvidence::FixtureTested, ProviderCapabilities::default()).is_none());
        assert!(CapabilityProfile::new("bad/provider", "model", CapabilityEvidence::NotTested, ProviderCapabilities::default()).is_none());
    }

    #[test]
    fn capability_eligibility_requires_every_modality_format_and_transport_constraint() {
        let mut capabilities = ProviderCapabilities::text_only(true);
        capabilities.input.insert(Modality::Image);
        capabilities.input_mime_types.insert("image/png".into());
        capabilities.max_input_bytes = Some(1024);
        capabilities.context_tokens = Some(8192);
        let profile = CapabilityProfile::new(
            "chatgpt", "model-exact", CapabilityEvidence::FixtureTested, capabilities
        ).unwrap();
        let mut required = CapabilityRequirements::default();
        required.input.insert(Modality::Text);
        required.input.insert(Modality::Image);
        required.input_mime_types.insert("image/png".into());
        required.streaming = true;
        required.input_bytes = Some(1024);
        required.context_tokens = Some(4096);
        assert!(profile.is_eligible_for(&required));
        required.output.insert(Modality::Image);
        assert!(!profile.is_eligible_for(&required));
        required.output.clear();
        required.input_mime_types.insert("image/webp".into());
        assert!(!profile.is_eligible_for(&required));
        required.input_mime_types.remove("image/webp");
        required.input_bytes = Some(1025);
        assert!(!profile.is_eligible_for(&required));
        let untested = CapabilityProfile::new(
            "chatgpt", "model-exact", CapabilityEvidence::NotTested,
            ProviderCapabilities::default()
        ).unwrap();
        assert!(!untested.is_eligible_for(&required));
    }

    #[test]
    fn media_debug_redacts_url_payload_and_file_identifier() {
        let source = MediaSource::HttpsUrl { url: "https://private.example/secret".into() };
        let debug = format!("{source:?}");
        assert!(!debug.contains("private.example"));
        let source = MediaSource::Inline { bytes: vec![7; 100] };
        let debug = format!("{source:?}");
        assert!(!debug.contains("7, 7"));
        assert!(debug.contains("100 bytes"));
    }

    #[test]
    fn capability_profiles_do_not_advertise_unverified_support() {
        assert!(CapabilityProfile::new(
            "chatgpt", "gpt-4o", CapabilityEvidence::NotTested,
            ProviderCapabilities::text_only(true)
        ).is_none());
        assert!(CapabilityProfile::new(
            "chatgpt", "gpt-4o", CapabilityEvidence::Unsupported,
            ProviderCapabilities::default()
        ).is_some());
        assert!(CapabilityProfile::new(
            "chatgpt", "gpt-4o", CapabilityEvidence::FixtureTested,
            ProviderCapabilities::text_only(true)
        ).is_some());
    }

    #[test]
    fn event_sequence_rejects_reordering_and_events_after_terminal() {
        let completed = SequencedChatEvent { sequence: 2, event: ChatOutputEvent::Completed };
        let cancelled = SequencedChatEvent { sequence: 2, event: ChatOutputEvent::Cancelled };
        let delta = SequencedChatEvent { sequence: 3, event: ChatOutputEvent::TextDelta { text: "late".into() } };
        assert_eq!(validate_event_sequence(&[completed.clone(), delta.clone()]), Err(EventSequenceError::EventAfterTerminal));
        assert_eq!(validate_event_sequence(&[completed.clone(), cancelled]), Err(EventSequenceError::EventAfterTerminal));
        assert_eq!(validate_event_sequence(&[delta.clone(), delta]), Err(EventSequenceError::NonIncreasingSequence));
        assert!(validate_event_sequence(&[]).is_ok());
    }

    #[test]
    fn output_events_preserve_modality_sequence_and_terminal_event() {
        let events = vec![
            SequencedChatEvent { sequence: 0, event: ChatOutputEvent::TextDelta { text: "caption".into() } },
            SequencedChatEvent { sequence: 1, event: ChatOutputEvent::Image { source: MediaSource::GatewayFile { file_id: id() }, mime_type: "image/png".into() } },
            SequencedChatEvent { sequence: 2, event: ChatOutputEvent::Completed },
        ];
        let decoded: Vec<SequencedChatEvent> = serde_json::from_str(&serde_json::to_string(&events).unwrap()).unwrap();
        assert_eq!(decoded, events);
        assert!(matches!(decoded.last().unwrap().event, ChatOutputEvent::Completed));
    }
}
