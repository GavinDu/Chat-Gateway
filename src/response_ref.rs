//! Response reference shown at the end of every delivered answer:
//! `<provider>-s<session>-r<request>`, for example
//! `chatgpt-s6761c3a2-r53889bc0`.
//!
//! - `session` is the provider's own conversation id (from the reopenable
//!   thread URL, e.g. `chatgpt.com/c/<id>`) when the attempt opened one,
//!   otherwise the gateway conversation id.
//! - `request` is the gateway request id, the key of the owner-only request
//!   audit (`GET /v1/audit/requests/<reference>` accepts the whole reference).
//!
//! Clients send earlier answers back as history. The reference is removed
//! from assistant history before prompts are built, so providers never see it
//! and conversation snapshots still match the stored answer.

const TOKEN_LEN: usize = 8;

/// Lowercase ASCII alphanumerics only, first `TOKEN_LEN` of them.
fn short_token(value: &str) -> Option<String> {
    let token: String = value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(TOKEN_LEN)
        .collect();
    (!token.is_empty()).then_some(token)
}

/// Last non-empty path segment of a provider thread URL.
fn thread_session(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let segment = parsed
        .path_segments()?
        .rev()
        .find(|segment| !segment.is_empty())?
        .to_owned();
    short_token(&segment)
}

pub(crate) fn reference(
    provider: &str,
    thread_url: Option<&str>,
    conversation_id: &str,
    request_id: &str,
) -> String {
    let provider: String = provider
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let session = thread_url
        .and_then(thread_session)
        .or_else(|| short_token(conversation_id))
        .unwrap_or_else(|| "0".repeat(TOKEN_LEN));
    let request = short_token(request_id).unwrap_or_else(|| "0".repeat(TOKEN_LEN));
    format!("{provider}-s{session}-r{request}")
}

/// Text appended to the delivered answer.
pub(crate) fn footer(reference: &str) -> String {
    format!("\n\n`{reference}`")
}

fn is_reference(value: &str) -> bool {
    let Some((provider, rest)) = value.split_once("-s") else {
        return false;
    };
    let Some((session, request)) = rest.split_once("-r") else {
        return false;
    };
    !provider.is_empty()
        && provider
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && [session, request].iter().all(|token| {
            (1..=TOKEN_LEN).contains(&token.len())
                && token
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Remove a trailing reference footer from an earlier assistant answer.
pub(crate) fn strip_footer(content: &str) -> &str {
    let trimmed = content.trim_end();
    let Some(body) = trimmed.strip_suffix('`') else {
        return content;
    };
    let Some(start) = body.rfind('`') else {
        return content;
    };
    if !is_reference(&body[start + 1..]) {
        return content;
    }
    let before = &body[..start];
    // The footer is always on its own line; never cut an inline code span.
    if !(before.is_empty() || before.ends_with('\n')) {
        return content;
    }
    before.trim_end()
}

/// Request-id prefix from a reference or a bare id prefix, for audit lookup.
pub(crate) fn audit_request_prefix(id: &str) -> Option<String> {
    let candidate = if is_reference(id) {
        id.rsplit_once("-r")?.1
    } else {
        id
    };
    (candidate.len() >= TOKEN_LEN
        && candidate.len() <= 36
        && candidate
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-'))
    .then(|| candidate.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_uses_provider_thread_then_conversation() {
        assert_eq!(
            reference(
                "chatgpt",
                Some("https://chatgpt.com/c/6761c3a2-0b1e-800d-9e3f-1a2b3c4d5e6f"),
                "conv-unused",
                "53889bc0-59bd-45f0-9951-bfb3f3782256",
            ),
            "chatgpt-s6761c3a2-r53889bc0"
        );
        assert_eq!(
            reference(
                "metaai",
                Some("https://www.meta.ai/prompt/AbC123xyz9/"),
                "x",
                "888ac2bf-4b05"
            ),
            "metaai-sabc123xy-r888ac2bf"
        );
        assert_eq!(
            reference("metaai", None, "f00dcafe-1234", "888ac2bf-4b05"),
            "metaai-sf00dcafe-r888ac2bf"
        );
        assert_eq!(
            reference("chatgpt", Some("not a url"), "", "unknown"),
            "chatgpt-s00000000-runknown"
        );
    }

    #[test]
    fn footer_round_trips_and_only_strips_a_reference_line() {
        let reference = "chatgpt-s6761c3a2-r53889bc0";
        let answer = format!("Done.\n\n```sh\nls\n```{}", footer(reference));
        assert_eq!(strip_footer(&answer), "Done.\n\n```sh\nls\n```");
        assert_eq!(
            strip_footer(&format!("{answer}\n")),
            "Done.\n\n```sh\nls\n```"
        );
        for kept in [
            "Run `ls`",
            "Use `chatgpt-s1-r2` here",
            "```\ncode\n```",
            "`not-a-reference`",
            "",
        ] {
            assert_eq!(strip_footer(kept), kept);
        }
        assert_eq!(strip_footer(&footer(reference)), "");
    }

    #[test]
    fn audit_prefix_accepts_reference_or_id_prefix_only() {
        assert_eq!(
            audit_request_prefix("chatgpt-s6761c3a2-r53889bc0").as_deref(),
            Some("53889bc0")
        );
        assert_eq!(
            audit_request_prefix("53889BC0").as_deref(),
            Some("53889bc0")
        );
        for rejected in ["5388", "53889bc0%", "x' OR 1=1", "chatgpt-s1-runknown"] {
            assert_eq!(audit_request_prefix(rejected), None);
        }
    }
}
