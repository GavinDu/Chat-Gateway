//! Detect provider UI failure notices that currently look like answers.
//!
//! Browser adapters already treat a few ChatGPT and Gemini bubbles as failed
//! turns. Other providers, and scripted backends used in tests, can still
//! return the same class of text as a successful reply. Matching is whole-text
//! only, so a real answer that quotes one of these sentences is kept.

/// Prefix stored on the typed backend error when an adapter converts a
/// failure notice into a failed turn. The original notice follows it.
pub(crate) const NOTICE_ERROR_PREFIX: &str = "provider failure notice: ";

const GENERIC: &[&str] = &[
    "something went wrong",
    "something went wrong. please try again",
    "an error occurred",
    "an error occurred. please try again",
    "unable to generate a response",
    "i couldn't generate a response",
    "i could not generate a response",
    "you've reached your limit",
    "you have reached your limit",
    "you've reached the limit",
    "too many requests",
    "rate limit exceeded",
    "this content may violate our usage policies",
    "this content may violate our content policy",
];

const CHATGPT: &[&str] = &[
    "this response couldn't load",
    "this response couldn\u{2019}t load",
    "something went wrong while generating the response.",
    "something went wrong. if this issue persists please contact us through our help center at help.openai.com.",
    "there was an error generating a response",
];

const GEMINI: &[&str] = &[
    "i encountered an error doing what you asked. could you try again?",
    "something went wrong. please try again.",
    "i'm having a hard time fulfilling your request. can i help you with something else instead?",
    "i seem to be encountering an error. can i try something else for you?",
];

/// Whole visible text of a turn that is the provider's own failure notice.
pub(crate) fn failure_notice(provider: &str, text: Option<&str>) -> Option<String> {
    let text = text?.trim();
    if text.is_empty() || text.chars().count() > 280 {
        return None;
    }
    let mut normalized = text.to_lowercase();
    if provider == "gemini" {
        if let Some(rest) = normalized.strip_prefix("gemini said") {
            normalized = rest.trim().to_owned();
        }
    }
    let normalized = normalized
        .trim_end_matches(['.', '!', '?'])
        .replace('\u{2019}', "'");
    if matches_notice(provider, &normalized) {
        Some(text.to_owned())
    } else {
        None
    }
}

pub(crate) fn is_failure_notice(provider: &str, text: Option<&str>) -> bool {
    failure_notice(provider, text).is_some()
}

/// Notice text carried by a collected answer or a backend error message.
pub(crate) fn notice_from_attempt(
    provider: &str,
    content: &str,
    error_message: Option<&str>,
) -> Option<String> {
    if let Some(notice) = failure_notice(provider, Some(content)) {
        return Some(notice);
    }
    let message = error_message?.trim();
    if let Some(notice) = message.strip_prefix(NOTICE_ERROR_PREFIX) {
        let notice = notice.trim();
        if !notice.is_empty() {
            return Some(notice.to_owned());
        }
    }
    failure_notice(provider, Some(message))
}

pub(crate) fn notice_error_message(notice: &str) -> String {
    format!("{NOTICE_ERROR_PREFIX}{notice}")
}

fn matches_notice(provider: &str, normalized: &str) -> bool {
    let listed = match provider {
        "chatgpt" => CHATGPT,
        "gemini" => GEMINI,
        _ => &[],
    };
    listed
        .iter()
        .chain(GENERIC.iter())
        .any(|notice| notice_key(notice) == normalized)
}

fn notice_key(notice: &str) -> String {
    notice
        .trim()
        .to_lowercase()
        .trim_end_matches(['.', '!', '?'])
        .replace('\u{2019}', "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chatgpt_failure_notices_are_recognized_only_as_the_whole_text() {
        for text in [
            "This response couldn\u{2019}t load",
            "This response couldn't load.",
            "  Something went wrong while generating the response. ",
            "There was an error generating a response",
        ] {
            assert!(is_failure_notice("chatgpt", Some(text)), "{text}");
        }
        for text in [
            "The UI said: This response couldn't load",
            "This response couldn't load because the file was too big; here is a summary.",
            "",
        ] {
            assert!(!is_failure_notice("chatgpt", Some(text)), "{text}");
        }
        assert!(!is_failure_notice("chatgpt", None));
    }

    #[test]
    fn gemini_failure_notice_is_recognized_with_or_without_its_heading() {
        for text in [
            "I encountered an error doing what you asked. Could you try again?",
            "Gemini said\n\nI encountered an error doing what you asked. Could you try again?",
            "  Something went wrong. Please try again. ",
            "I'm having a hard time fulfilling your request. Can I help you with something else instead?",
            "I seem to be encountering an error. Can I try something else for you?",
        ] {
            assert!(is_failure_notice("gemini", Some(text)), "{text}");
        }
        assert!(!is_failure_notice(
            "gemini",
            Some("I encountered an error doing what you asked, so here is a workaround.")
        ));
    }

    #[test]
    fn generic_provider_error_text_is_detected_on_every_provider() {
        assert_eq!(
            failure_notice("metaai", Some("Something went wrong. Please try again.")).as_deref(),
            Some("Something went wrong. Please try again.")
        );
        assert!(is_failure_notice("qwen", Some("You've reached your limit")));
        assert!(is_failure_notice(
            "claude",
            Some("This content may violate our usage policies")
        ));
        assert!(!is_failure_notice(
            "metaai",
            Some("Something went wrong in the second act, so the hero left.")
        ));
    }

    #[test]
    fn notice_is_recovered_from_adapter_error_text() {
        let message = notice_error_message("This response couldn't load");
        assert_eq!(
            notice_from_attempt("chatgpt", "", Some(&message)).as_deref(),
            Some("This response couldn't load")
        );
        assert!(notice_from_attempt("chatgpt", "", Some("synthetic failure")).is_none());
    }
}
