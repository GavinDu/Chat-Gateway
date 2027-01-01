//! Limit-aware compaction of earlier tool results (#2179).
//!
//! A provider with a small input limit (Gemini: 31,000 characters) cannot
//! hold an agent's whole tool history. Before prompt fitting drops whole
//! messages, two reductions that lose little run on the transcript:
//!
//! - **Superseded file reads.** A file read whose file was read again or
//!   edited later in the conversation becomes a one-line note: the newer
//!   read is what counts, and repeated reads are what made agents loop
//!   (#2129).
//! - **Shell output.** Long command output keeps its failures, errors and
//!   summary lines; passing-test lines and build progress are counted, not
//!   repeated. Every cut says how to get the full output back.
//!
//! The newest tool results (what the model acts on now) are never touched,
//! no other role is touched, and a reduction that does not save at least a
//! fifth of a result is not applied. The idea follows rtk-ai/rtk's command
//! output filters; this is an independent implementation.

use crate::memory::ChatMessage;
use regex::Regex;
use serde_json::Value;

/// Shell output shorter than this is left as it is.
const SHELL_MIN_CHARS: usize = 1_500;
/// After dropping noise, longer shell output keeps only its important lines.
const SHELL_TARGET_CHARS: usize = 3_000;
/// Lines kept from the start and the end of long shell output.
const HEAD_LINES: usize = 12;
const TAIL_LINES: usize = 25;
/// Lines kept after an important line (a failure's assertion and location).
const CONTEXT_AFTER: usize = 4;

const READ_TOOLS: &[&str] = &["read", "read_file", "view", "view_file", "open_file"];
const EDIT_TOOLS: &[&str] = &[
    "edit",
    "write",
    "write_file",
    "multiedit",
    "create_file",
    "str_replace",
    "str_replace_editor",
    "apply_patch",
    "patch",
];
const SEARCH_TOOLS: &[&str] = &["grep", "glob", "search_files"];
const SHELL_TOOLS: &[&str] = &[
    "bash",
    "shell",
    "run_shell_command",
    "run_command",
    "execute_command",
    "exec",
    "terminal",
];
const PATH_KEYS: &[&str] = &["filePath", "file_path", "path", "file", "filename"];
const COMMAND_KEYS: &[&str] = &["command", "cmd"];

/// Whether a tool reads, edits, searches or runs a command. An agent cannot
/// work without these, so a small catalog gives them up last (#2325).
pub(crate) fn is_working_tool(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [READ_TOOLS, EDIT_TOOLS, SEARCH_TOOLS, SHELL_TOOLS]
        .iter()
        .any(|tools| tools.contains(&name.as_str()))
}

/// Content-free account of one compaction, for the audit span.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompactionReport {
    pub(crate) reads_superseded: usize,
    pub(crate) read_chars_saved: usize,
    pub(crate) shell_results_compacted: usize,
    pub(crate) shell_chars_saved: usize,
}

impl CompactionReport {
    pub(crate) fn changed(&self) -> bool {
        self.reads_superseded > 0 || self.shell_results_compacted > 0
    }

    pub(crate) fn chars_saved(&self) -> usize {
        self.read_chars_saved + self.shell_chars_saved
    }
}

/// What a tool result is the answer to.
#[derive(Debug, Clone, PartialEq)]
enum CallKind {
    /// `lines` is the half-open line window read; `None` is the whole file.
    /// `other` holds any further arguments, which must match to compare.
    Read {
        path: String,
        lines: Option<(u64, u64)>,
        other: String,
    },
    Edit {
        path: String,
    },
    Shell {
        command: String,
    },
    Other,
}

/// The calls in an assistant turn, in order: `(name, arguments)`.
fn assistant_calls(content: &str) -> Vec<(String, Value)> {
    let fence = format!("```{}\n", crate::tool_calls::FENCE_LANGUAGE);
    let mut calls = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(&fence) {
        let body = &rest[start + fence.len()..];
        let Some(end) = body.find("\n```") else {
            break;
        };
        if let Ok(call) = serde_json::from_str::<Value>(&body[..end]) {
            if let Some(name) = call.get("name").and_then(Value::as_str) {
                let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
                calls.push((name.to_owned(), arguments));
            }
        }
        rest = &body[end + 4..];
    }
    calls
}

/// `(tool name, body)` of a transcript tool result.
fn split_result(content: &str) -> (Option<&str>, &str) {
    if let Some(rest) = content.strip_prefix("Result of tool `") {
        if let Some(end) = rest.find("`:\n") {
            return (Some(&rest[..end]), &rest[end + 3..]);
        }
    }
    match content.strip_prefix("Tool result:\n") {
        Some(body) => (None, body),
        None => (None, content),
    }
}

fn string_arg(arguments: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| arguments.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
}

fn classify(name: &str, arguments: &Value) -> CallKind {
    let name = name.to_ascii_lowercase();
    if READ_TOOLS.contains(&name.as_str()) {
        if let Some(path) = string_arg(arguments, PATH_KEYS) {
            let lines = line_window(arguments);
            // Arguments other than the path and the line window must match.
            let mut rest = arguments.clone();
            if let Some(object) = rest.as_object_mut() {
                for key in PATH_KEYS
                    .iter()
                    .chain(START_KEYS)
                    .chain(COUNT_KEYS)
                    .chain(END_KEYS)
                {
                    object.remove(*key);
                }
            }
            let other = match rest {
                Value::Object(object) if object.is_empty() => String::new(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            return CallKind::Read { path, lines, other };
        }
    }
    if EDIT_TOOLS.contains(&name.as_str()) {
        if let Some(path) = string_arg(arguments, PATH_KEYS) {
            return CallKind::Edit { path };
        }
    }
    if SHELL_TOOLS.contains(&name.as_str()) {
        if let Some(command) = string_arg(arguments, COMMAND_KEYS) {
            return CallKind::Shell { command };
        }
    }
    CallKind::Other
}

/// The call each tool message answers, by position: results follow their
/// assistant turn, and a result with a tool name takes the first unanswered
/// call of that name.
fn result_kinds(messages: &[ChatMessage]) -> Vec<Option<CallKind>> {
    let mut kinds = vec![None; messages.len()];
    let mut pending: Vec<Option<(String, Value)>> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role.eq_ignore_ascii_case("assistant") {
            pending = assistant_calls(&message.content)
                .into_iter()
                .map(Some)
                .collect();
            continue;
        }
        if !message.role.eq_ignore_ascii_case("tool") {
            pending.clear();
            continue;
        }
        let (name, _) = split_result(&message.content);
        let slot = match name {
            Some(name) => pending
                .iter()
                .position(|call| call.as_ref().is_some_and(|(call, _)| call == name)),
            None => pending.iter().position(Option::is_some),
        };
        if let Some((name, arguments)) = slot.and_then(|slot| pending[slot].take()) {
            kinds[index] = Some(classify(&name, &arguments));
        }
    }
    kinds
}

/// Index of the first message of the trailing tool-result batch, or the
/// transcript length when it does not end in tool results.
fn newest_results_start(messages: &[ChatMessage]) -> usize {
    let mut start = messages.len();
    while start > 0 && messages[start - 1].role.eq_ignore_ascii_case("tool") {
        start -= 1;
    }
    start
}

/// Line-window argument names: a start, a count, or an inclusive end.
const START_KEYS: &[&str] = &["offset", "start_line", "startLine", "line"];
const COUNT_KEYS: &[&str] = &["limit", "lines", "max_lines"];
const END_KEYS: &[&str] = &["end_line", "endLine"];

fn number_arg(arguments: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| arguments.get(*key)?.as_u64())
}

/// The half-open line window a read covers, or `None` for the whole file.
/// A start without a count or end reads to the end of the file.
fn line_window(arguments: &Value) -> Option<(u64, u64)> {
    let start = number_arg(arguments, START_KEYS);
    let count = number_arg(arguments, COUNT_KEYS);
    let end = number_arg(arguments, END_KEYS);
    if start.is_none() && count.is_none() && end.is_none() {
        return None;
    }
    let start = start.unwrap_or(0);
    let end = match (count, end) {
        (Some(count), _) => start.saturating_add(count),
        (None, Some(end)) => end.saturating_add(1),
        (None, None) => u64::MAX,
    };
    Some((start, end.max(start)))
}

/// Whether the later windows together cover the earlier one. The whole
/// file is covered only by a later read of the whole file.
fn windows_cover(earlier: Option<(u64, u64)>, later: &[Option<(u64, u64)>]) -> bool {
    let Some((start, end)) = earlier else {
        return later.iter().any(Option::is_none);
    };
    if later.iter().any(Option::is_none) {
        return true;
    }
    let mut windows: Vec<(u64, u64)> = later.iter().flatten().copied().collect();
    windows.sort_unstable();
    let mut reached = start;
    for (window_start, window_end) in windows {
        if window_start > reached {
            break;
        }
        reached = reached.max(window_end);
        if reached >= end {
            return true;
        }
    }
    reached >= end
}

fn superseded_note(name: Option<&str>, path: &str, chars: usize, edited: bool) -> String {
    let why = if edited {
        "the file was changed later in this conversation"
    } else {
        "the same file was read again later in this conversation"
    };
    let header = match name {
        Some(name) => format!("Result of tool `{name}`:\n"),
        None => "Tool result:\n".to_owned(),
    };
    format!(
        "{header}[gateway: an earlier read of `{path}` ({chars} characters) is omitted to fit this provider's input limit because {why}; read the file again if you need its current content]"
    )
}

struct ShellFilter {
    noise: Vec<(Regex, &'static str)>,
    important: Regex,
}

impl ShellFilter {
    fn new() -> Self {
        let noise = [
            (r"^test \S.* \.\.\. ok$", "passing test"),
            (r"^\S+::\S+ PASSED\b", "passing test"),
            (r"^\s*(✓|√|PASS)\s", "passing test"),
            (
                r"^\s*(Compiling|Checking|Downloaded|Downloading|Fresh|Blocking|Locking|Updating|Adding|Installing|Collecting|Requirement already satisfied)\b",
                "progress",
            ),
            (r"^\s*\[?[#=>\-. ]*\]?\s*\d{1,3}%", "progress"),
        ]
        .into_iter()
        .filter_map(|(pattern, label)| Regex::new(pattern).ok().map(|regex| (regex, label)))
        .collect();
        let important = Regex::new(
            r"(?i)(error|warning|fail|panic|assert|exception|traceback|expected|\bleft\b|\bright\b|not ok|^E\s|--> |test result|passed|summary|exit (code|status))",
        )
        .expect("static pattern");
        Self { noise, important }
    }

    /// Shorter shell output, or `None` when no worthwhile reduction exists.
    fn compact(&self, command: &str, body: &str) -> Option<String> {
        let original = body.chars().count();
        if original < SHELL_MIN_CHARS {
            return None;
        }
        let lines: Vec<&str> = body.lines().collect();
        let mut passing = 0usize;
        let mut progress = 0usize;
        let mut kept: Vec<usize> = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            match self
                .noise
                .iter()
                .find(|(regex, _)| regex.is_match(line))
                .map(|(_, label)| *label)
            {
                Some("passing test") => passing += 1,
                Some(_) => progress += 1,
                None => kept.push(index),
            }
        }
        let length = |indices: &[usize]| indices.iter().map(|&i| lines[i].len() + 1).sum::<usize>();
        if length(&kept) > SHELL_TARGET_CHARS {
            // Keep the start, the end, and every important line with the
            // lines that explain it.
            let mut keep = vec![false; lines.len()];
            for &index in kept.iter().take(HEAD_LINES) {
                keep[index] = true;
            }
            for &index in kept.iter().rev().take(TAIL_LINES) {
                keep[index] = true;
            }
            for (position, &index) in kept.iter().enumerate() {
                if self.important.is_match(lines[index]) {
                    for &follow in kept.iter().skip(position).take(CONTEXT_AFTER + 1) {
                        keep[follow] = true;
                    }
                    if position > 0 {
                        keep[kept[position - 1]] = true;
                    }
                }
            }
            kept.retain(|&index| keep[index]);
        }
        let mut out = String::new();
        let mut previous: Option<usize> = None;
        let mut gap_lines = 0usize;
        for &index in &kept {
            if let Some(previous) = previous {
                let skipped = (previous + 1..index)
                    .filter(|&i| !self.noise.iter().any(|(regex, _)| regex.is_match(lines[i])))
                    .count();
                if skipped > 0 {
                    gap_lines += skipped;
                    out.push_str(&format!("[... {skipped} lines ...]\n"));
                }
            }
            out.push_str(lines[index]);
            out.push('\n');
            previous = Some(index);
        }
        let mut dropped = Vec::new();
        if passing > 0 {
            dropped.push(format!("{passing} passing-test lines"));
        }
        if progress > 0 {
            dropped.push(format!("{progress} progress lines"));
        }
        if gap_lines > 0 {
            dropped.push(format!("{gap_lines} other lines"));
        }
        let shown: String = command.chars().take(120).collect();
        let note = format!(
            "[gateway: output of `{shown}` shortened to fit this provider's input limit ({} omitted); run the command again for the full output]\n",
            dropped.join(", ")
        );
        let compacted = format!("{note}{}", out.trim_end());
        // Never worse: keep the original unless a fifth or more is saved.
        (compacted.chars().count() * 5 <= original * 4).then_some(compacted)
    }
}

/// [`crate::context::fit_replay_messages_with_manifest`] after compacting earlier tool results (#2179):
/// superseded file reads become notes and long shell output keeps its
/// failures and summary, so fewer whole messages have to be dropped. A
/// prompt that already fits is returned unchanged with an empty report.
pub(crate) fn fit_with_compaction<F>(
    messages: &[ChatMessage],
    max_chars: usize,
    render: F,
) -> Option<(String, crate::context::FitManifest, CompactionReport)>
where
    F: Fn(&[ChatMessage]) -> String,
{
    let whole = render(messages);
    if whole.chars().count() <= max_chars {
        let manifest = crate::context::FitManifest {
            messages: messages.len(),
            ..Default::default()
        };
        return Some((whole, manifest, Default::default()));
    }
    let (compacted, report) = compact_tool_results(messages);
    let (prompt, manifest) =
        crate::context::fit_replay_messages_with_manifest(&compacted, max_chars, render)?;
    Some((prompt, manifest, report))
}

/// Compact earlier tool results; the newest batch is never changed.
pub(crate) fn compact_tool_results(
    messages: &[ChatMessage],
) -> (Vec<ChatMessage>, CompactionReport) {
    let kinds = result_kinds(messages);
    let protected_from = newest_results_start(messages);
    let mut out = messages.to_vec();
    let mut report = CompactionReport::default();
    let shell = ShellFilter::new();
    for index in 0..protected_from {
        let Some(kind) = &kinds[index] else {
            continue;
        };
        let (name, body) = split_result(&messages[index].content);
        let chars = body.chars().count();
        match kind {
            CallKind::Read { path, lines, other } => {
                let later_kinds = || kinds[index + 1..].iter().flatten();
                let edited = later_kinds()
                    .any(|later| matches!(later, CallKind::Edit { path: p } if p == path));
                let later_windows: Vec<Option<(u64, u64)>> = later_kinds()
                    .filter_map(|later| match later {
                        CallKind::Read {
                            path: later_path,
                            lines: later_lines,
                            other: later_other,
                        } if later_path == path && later_other == other => Some(*later_lines),
                        _ => None,
                    })
                    .collect();
                let later = if edited {
                    Some(true)
                } else {
                    windows_cover(*lines, &later_windows).then_some(false)
                };
                if let Some(edited) = later {
                    let note = superseded_note(name, path, chars, edited);
                    let saved = messages[index]
                        .content
                        .chars()
                        .count()
                        .saturating_sub(note.chars().count());
                    if saved > 0 {
                        out[index].content = note;
                        report.reads_superseded += 1;
                        report.read_chars_saved += saved;
                    }
                }
            }
            CallKind::Shell { command } => {
                if let Some(compacted) = shell.compact(command, body) {
                    let header = match name {
                        Some(name) => format!("Result of tool `{name}`:\n"),
                        None => "Tool result:\n".to_owned(),
                    };
                    let content = format!("{header}{compacted}");
                    report.shell_results_compacted += 1;
                    report.shell_chars_saved += messages[index]
                        .content
                        .chars()
                        .count()
                        .saturating_sub(content.chars().count());
                    out[index].content = content;
                }
            }
            CallKind::Edit { .. } | CallKind::Other => {}
        }
    }
    (out, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_owned(),
            content: content.to_owned(),
        }
    }

    fn call(name: &str, arguments: Value) -> ChatMessage {
        msg(
            "assistant",
            &crate::tool_calls::render_assistant_turn(
                "",
                &[crate::conversation_ir::ToolCall {
                    id: "call_x".to_owned(),
                    name: name.to_owned(),
                    arguments,
                    ordinal: 0,
                }],
            ),
        )
    }

    fn result(name: &str, body: &str) -> ChatMessage {
        msg(
            "tool",
            &crate::tool_calls::render_tool_result(Some(name), body),
        )
    }

    fn file(lines: usize) -> String {
        (1..=lines)
            .map(|n| format!("{n:05}| let value_{n} = compute({n});"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_file_read_again_later_becomes_a_note_and_the_newest_stays() {
        let read = |path: &str| call("read", serde_json::json!({"filePath": path}));
        let messages = vec![
            msg("system", "client instructions"),
            msg("user", "task"),
            read("src/a.rs"),
            result("read", &file(200)),
            read("src/b.rs"),
            result("read", &file(150)),
            read("src/a.rs"),
            result("read", &file(200)),
        ];
        let (out, report) = compact_tool_results(&messages);
        assert_eq!(report.reads_superseded, 1);
        assert!(out[3].content.contains("earlier read of `src/a.rs`"));
        assert!(out[3].content.starts_with("Result of tool `read`:\n"));
        assert!(!out[3].content.contains("compute(1)"));
        // b.rs was never read again; the newest read is never touched.
        assert_eq!(out[5], messages[5]);
        assert_eq!(out[7], messages[7]);
        assert!(report.read_chars_saved > 5_000);
    }

    #[test]
    fn a_partial_read_is_superseded_only_by_the_same_range_or_a_full_read() {
        let messages = vec![
            msg("user", "task"),
            call(
                "read",
                serde_json::json!({"filePath": "a.rs", "offset": 1, "limit": 50}),
            ),
            result("read", &file(50)),
            call(
                "read",
                serde_json::json!({"filePath": "a.rs", "offset": 51, "limit": 50}),
            ),
            result("read", &file(50)),
            msg("user", "next"),
        ];
        let (_, report) = compact_tool_results(&messages);
        assert_eq!(report.reads_superseded, 0, "different ranges both stay");

        // A window covered by later overlapping windows is superseded (#2183).
        let mut overlapped = messages.clone();
        overlapped.insert(
            5,
            call(
                "read",
                serde_json::json!({"filePath": "a.rs", "offset": 0, "limit": 30}),
            ),
        );
        overlapped.insert(6, result("read", &file(30)));
        overlapped.insert(
            7,
            call(
                "read",
                serde_json::json!({"filePath": "a.rs", "offset": 25, "limit": 40}),
            ),
        );
        overlapped.insert(8, result("read", &file(40)));
        let (out, report) = compact_tool_results(&overlapped);
        assert_eq!(
            report.reads_superseded, 1,
            "only 1..51 is covered by 0..30 + 25..65"
        );
        assert!(out[2].content.contains("earlier read of `a.rs`"));
        assert_eq!(out[4], overlapped[4], "51..101 is not covered");

        let mut later_full = messages.clone();
        later_full.insert(5, call("read", serde_json::json!({"filePath": "a.rs"})));
        later_full.insert(6, result("read", &file(100)));
        let (_, report) = compact_tool_results(&later_full);
        assert_eq!(report.reads_superseded, 2);
    }

    #[test]
    fn an_edited_file_drops_its_stale_read() {
        // OpenCode's and Hermes Agent's edit tools.
        for (tool, arguments) in [
            (
                "edit",
                serde_json::json!({"filePath": "a.rs", "oldString": "x", "newString": "y"}),
            ),
            (
                "patch",
                serde_json::json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
            ),
        ] {
            let messages = vec![
                msg("user", "task"),
                call("read", serde_json::json!({"filePath": "a.rs"})),
                result("read", &file(100)),
                call(tool, arguments),
                result(tool, "Edit applied successfully."),
                msg("user", "next"),
            ];
            let (out, report) = compact_tool_results(&messages);
            assert_eq!(report.reads_superseded, 1, "{tool}");
            assert!(out[2].content.contains("the file was changed later"));
            assert_eq!(out[4], messages[4]);
        }
    }

    #[test]
    fn long_test_output_keeps_failures_and_summary_only() {
        let mut body = String::new();
        for n in 0..40 {
            body.push_str(&format!("   Compiling crate_{n} v0.1.0\n"));
        }
        body.push_str("running 300 tests\n");
        for n in 0..300 {
            body.push_str(&format!("test module::case_{n} ... ok\n"));
        }
        body.push_str("test module::broken ... FAILED\n\nfailures:\n\n---- module::broken stdout ----\nthread 'module::broken' panicked at src/lib.rs:10:5:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n");
        body.push_str("test result: FAILED. 300 passed; 1 failed; 0 ignored\n");
        let messages = vec![
            msg("user", "task"),
            call("bash", serde_json::json!({"command": "cargo test"})),
            result("bash", &body),
            msg("user", "next"),
        ];
        let (out, report) = compact_tool_results(&messages);
        assert_eq!(report.shell_results_compacted, 1);
        let text = &out[2].content;
        assert!(
            text.starts_with("Result of tool `bash`:\n[gateway: output of `cargo test` shortened")
        );
        assert!(text.contains("300 passing-test lines"));
        assert!(text.contains("40 progress lines"));
        for kept in [
            "module::broken ... FAILED",
            "panicked at src/lib.rs:10:5",
            "left: 1",
            "right: 2",
            "test result: FAILED",
        ] {
            assert!(text.contains(kept), "{kept}");
        }
        assert!(!text.contains("case_17 ... ok"));
        assert!(text.chars().count() * 4 < body.chars().count());
    }

    #[test]
    fn short_or_incompressible_output_and_the_newest_results_are_unchanged() {
        let noisy: String = (0..200).map(|n| format!("test t{n} ... ok\n")).collect();
        // Under the target length with nothing to drop: only the note would be added.
        let dense: String = (0..100)
            .map(|n| format!("row {n}: value {}\n", n * 7))
            .collect();
        let messages = vec![
            msg("user", "task"),
            call("bash", serde_json::json!({"command": "echo hi"})),
            result("bash", "hi"),
            call("bash", serde_json::json!({"command": "cat table.txt"})),
            result("bash", &dense),
            call("bash", serde_json::json!({"command": "cargo test"})),
            result("bash", &noisy),
        ];
        let (out, report) = compact_tool_results(&messages);
        assert_eq!(out, messages, "{report:?}");
        assert!(!report.changed());
    }

    #[test]
    fn results_pair_with_their_calls_by_name_and_order() {
        let turn = msg(
            "assistant",
            &crate::tool_calls::render_assistant_turn(
                "two calls",
                &[
                    crate::conversation_ir::ToolCall {
                        id: "a".to_owned(),
                        name: "read".to_owned(),
                        arguments: serde_json::json!({"filePath": "x.rs"}),
                        ordinal: 0,
                    },
                    crate::conversation_ir::ToolCall {
                        id: "b".to_owned(),
                        name: "bash".to_owned(),
                        arguments: serde_json::json!({"command": "ls"}),
                        ordinal: 1,
                    },
                ],
            ),
        );
        let messages = vec![turn, result("bash", "out"), result("read", "file")];
        let kinds = result_kinds(&messages);
        assert_eq!(
            kinds[1],
            Some(CallKind::Shell {
                command: "ls".to_owned()
            })
        );
        assert_eq!(
            kinds[2],
            Some(CallKind::Read {
                path: "x.rs".to_owned(),
                lines: None,
                other: String::new()
            })
        );
    }

    #[test]
    fn compaction_keeps_more_of_the_conversation_inside_the_limit() {
        let read = |path: &str| ChatMessage {
            role: "assistant".to_owned(),
            content: crate::tool_calls::render_assistant_turn(
                "",
                &[crate::conversation_ir::ToolCall {
                    id: "c".to_owned(),
                    name: "read".to_owned(),
                    arguments: serde_json::json!({"filePath": path}),
                    ordinal: 0,
                }],
            ),
        };
        let body: String = (0..400).map(|n| format!("{n:05}| line {n}\n")).collect();
        let result = ChatMessage {
            role: "tool".to_owned(),
            content: crate::tool_calls::render_tool_result(Some("read"), &body),
        };
        let user = |text: &str| ChatMessage {
            role: "user".to_owned(),
            content: text.to_owned(),
        };
        // The same file read three times, then a different one.
        let messages = vec![
            user("task"),
            read("a.rs"),
            result.clone(),
            read("a.rs"),
            result.clone(),
            read("a.rs"),
            result.clone(),
            read("b.rs"),
            result.clone(),
        ];
        let limit = crate::context::render_prompt(&messages).chars().count() * 3 / 5;
        let (_, plain_omitted) =
            crate::context::fit_replay_messages(&messages, limit, crate::context::render_prompt)
                .unwrap();
        let (prompt, manifest, report) =
            fit_with_compaction(&messages, limit, crate::context::render_prompt).unwrap();
        assert!(plain_omitted > 0);
        assert_eq!(manifest.omitted(), 0, "only stale reads had to go");
        assert_eq!(report.reads_superseded, 2);
        assert!(prompt.chars().count() <= limit);
        // A prompt that fits is untouched.
        let (whole, manifest, report) =
            fit_with_compaction(&messages, usize::MAX, crate::context::render_prompt).unwrap();
        assert_eq!(whole, crate::context::render_prompt(&messages));
        assert_eq!((manifest.omitted(), report.changed()), (0, false));
    }

    #[test]
    fn line_windows_and_coverage() {
        let window = |v: Value| line_window(&v);
        assert_eq!(window(serde_json::json!({"filePath": "a"})), None);
        assert_eq!(
            window(serde_json::json!({"offset": 10, "limit": 5})),
            Some((10, 15))
        );
        assert_eq!(
            window(serde_json::json!({"start_line": 3, "end_line": 7})),
            Some((3, 8))
        );
        assert_eq!(
            window(serde_json::json!({"offset": 9})),
            Some((9, u64::MAX))
        );
        assert_eq!(window(serde_json::json!({"limit": 20})), Some((0, 20)));

        assert!(windows_cover(
            Some((10, 20)),
            &[Some((0, 12)), Some((12, 30))]
        ));
        assert!(!windows_cover(
            Some((10, 20)),
            &[Some((0, 12)), Some((13, 30))]
        ));
        assert!(windows_cover(Some((10, 20)), &[None]));
        assert!(!windows_cover(None, &[Some((0, 1_000_000))]));
        assert!(windows_cover(None, &[None]));
        assert!(!windows_cover(Some((0, 5)), &[]));
    }
}
