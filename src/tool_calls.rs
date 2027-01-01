//! OpenAI function tool calls over text-only browser providers (#1980).
//!
//! The provider never runs a tool. The gateway puts a compact tool protocol
//! in front of the prompt, the model answers with fenced `tool_call` blocks,
//! and the gateway returns them as OpenAI `tool_calls` for the client
//! (for example OpenCode) to execute. Tool history from the client goes back
//! to the provider as transcript text in the same fenced form.
use serde_json::{Map, Value};
use std::collections::HashMap;

/// Fence language the model is asked to use for a call.
pub(crate) const FENCE_LANGUAGE: &str = "tool_call";
/// Above this many protocol bytes, per-parameter descriptions are dropped.
const CATALOG_SOFT_LIMIT: usize = 16 * 1024;
const TOOL_DESCRIPTION_CHARS: usize = 320;
const PARAM_DESCRIPTION_CHARS: usize = 120;
/// Tools whose description is their interface past the first paragraph
/// (#2325): Hermes Agent's `tool_search` lists the tools it loads on demand,
/// and `execute_code` the functions its code may import. Nothing else in the
/// request names them.
const INTERFACE_IN_DESCRIPTION: &[&str] = &["tool_search", "execute_code"];
const INTERFACE_DESCRIPTION_CHARS: usize = 4_000;
const MAX_TOOLS: usize = 128;
/// Most tokens the whole tool protocol may take. Above it, whole tools are
/// left out (see [`ToolSet::select`]).
const CATALOG_TOKEN_LIMIT: usize = 16_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolChoice {
    Auto,
    Required,
    Named(String),
}

#[derive(Debug, Clone)]
struct ToolDef {
    name: String,
    description: String,
    parameters: Value,
}

/// Tools the client offered for this request. `None` from
/// [`ToolSet::from_request`] means a plain text request.
#[derive(Debug, Clone)]
pub(crate) struct ToolSet {
    tools: Vec<ToolDef>,
    choice: ToolChoice,
    parallel: bool,
}

/// Content-free record of how the offered tools were reduced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ToolSelection {
    pub(crate) offered: usize,
    /// Left out because the API key does not allow them.
    pub(crate) not_allowed: usize,
    /// Left out because the catalog would exceed its token limit.
    pub(crate) over_budget: usize,
    /// Per-parameter notes were left out; signatures stay complete.
    pub(crate) notes_dropped: bool,
}

impl ToolSelection {
    pub(crate) fn reduced(&self) -> bool {
        self.not_allowed > 0 || self.over_budget > 0 || self.notes_dropped
    }
}

/// How often models called each client tool name, weighted down by age
/// (#2129). It decides which tools a provider with a small input limit
/// keeps: tools nobody calls are left out first. Reloaded at startup from
/// the `tool_reply` audit spans, which record call names only.
#[derive(Debug, Default)]
pub(crate) struct ToolUsage {
    counts: std::sync::Mutex<HashMap<String, f64>>,
}

/// Audit span that records the names of the tools a reply called.
pub(crate) const TOOL_REPLY_SPAN: &str = "tool_reply";
/// A recorded call counts half as much for every week of age.
const USAGE_HALF_LIFE_MS: f64 = 7.0 * 86_400_000.0;

impl ToolUsage {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, f64>> {
        self.counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn record<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        let mut counts = self.lock();
        for name in names {
            *counts.entry(name.to_owned()).or_default() += 1.0;
        }
    }

    /// Warm start from past replies: (call names, time).
    pub(crate) fn seed(&self, past: &[(Vec<String>, i64)], now_ms: i64) {
        let mut counts = self.lock();
        for (names, at_ms) in past {
            let weight = 0.5f64.powf((now_ms - at_ms).max(0) as f64 / USAGE_HALF_LIFE_MS);
            for name in names {
                *counts.entry(name.clone()).or_default() += weight;
            }
        }
    }

    pub(crate) fn count(&self, name: &str) -> f64 {
        self.lock().get(name).copied().unwrap_or(0.0)
    }
}

/// Whether an assistant entry of this transcript called the tool.
fn already_called(name: &str, messages: &[crate::memory::ChatMessage]) -> bool {
    let call = format!("{{\"name\":\"{name}\"");
    messages
        .iter()
        .any(|message| message.role == "assistant" && message.content.contains(&call))
}

/// Provenance of a capability in the request-scoped registry.
///
/// This is deliberately not described as a gateway ACL: the existing
/// authentication context authorizes providers, not individual client tools.
/// The gateway can prove only that the authenticated request declared the
/// capability; the client remains responsible for enforcing its own tool
/// permissions when it executes the returned call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapabilityAuthorization {
    ClientDeclared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapabilityExecutionOwner {
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CapabilityProtocol {
    OpenAiCompatibleTextFenceV1,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolCapability {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: Value,
    pub(crate) authorization: CapabilityAuthorization,
    pub(crate) execution_owner: CapabilityExecutionOwner,
    pub(crate) protocol: CapabilityProtocol,
}

/// Deterministic, request-scoped view of the existing validated ToolSet.
/// It does not create a second tool catalog or an execution runtime.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CapabilityRegistry {
    capabilities: Vec<ToolCapability>,
}

impl CapabilityRegistry {
    /// Build a registry only from tools explicitly declared in this request.
    /// Sorting by stable tool name makes registry iteration independent of the
    /// order in which a client serialized its tool definitions.
    pub(crate) fn from_tool_set(tools: Option<&ToolSet>) -> Self {
        let mut capabilities = tools
            .into_iter()
            .flat_map(|set| set.tools.iter())
            .map(|tool| ToolCapability {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
                authorization: CapabilityAuthorization::ClientDeclared,
                execution_owner: CapabilityExecutionOwner::Client,
                protocol: CapabilityProtocol::OpenAiCompatibleTextFenceV1,
            })
            .collect::<Vec<_>>();
        capabilities.sort_by(|left, right| left.name.cmp(&right.name));
        Self { capabilities }
    }

    pub(crate) fn capabilities(&self) -> &[ToolCapability] {
        &self.capabilities
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.capabilities.is_empty()
    }

    /// Content-free size of the registry metadata used by diagnostics.
    pub(crate) fn metadata_bytes(&self) -> usize {
        self.capabilities.iter().fold(0usize, |total, capability| {
            let provenance = match capability.authorization {
                CapabilityAuthorization::ClientDeclared => "client_declared".len(),
            };
            let owner = match capability.execution_owner {
                CapabilityExecutionOwner::Client => "client".len(),
            };
            let protocol = match capability.protocol {
                CapabilityProtocol::OpenAiCompatibleTextFenceV1 => "openai_text_fence_v1".len(),
            };
            total
                .saturating_add(capability.name.len())
                .saturating_add(capability.description.len())
                .saturating_add(capability.parameters.to_string().len())
                .saturating_add(provenance)
                .saturating_add(owner)
                .saturating_add(protocol)
        })
    }
}

pub(crate) use crate::conversation_ir::ToolCall;

/// What the model answered on a tool-enabled request.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolReply {
    /// No tool call: an ordinary answer.
    Text,
    /// One or more calls, plus any text the model wrote around them.
    /// `repaired` is true when a call was accepted only after dropping
    /// trailing bracket characters.
    Calls {
        text: String,
        calls: Vec<ToolCall>,
        repaired: bool,
    },
    /// A `tool_call` block that is not a valid call of an offered tool. The
    /// answer is delivered as text; the reason is a fixed, content-free label.
    Invalid { reason: &'static str },
}

pub(crate) fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

impl ToolSet {
    /// Validate the OpenAI `tools` / `tool_choice` / `parallel_tool_calls`
    /// fields. `tool_choice: "none"` and an empty tool list both mean a plain
    /// text request.
    pub(crate) fn from_request(
        tools: Option<&Value>,
        tool_choice: Option<&Value>,
        parallel: Option<bool>,
    ) -> Result<Option<Self>, String> {
        let choice = match tool_choice {
            None | Some(Value::Null) => ToolChoice::Auto,
            Some(Value::String(choice)) => match choice.as_str() {
                "auto" => ToolChoice::Auto,
                "required" => ToolChoice::Required,
                "none" => return Ok(None),
                _ => return Err(format!("tool_choice '{choice}' is not supported")),
            },
            Some(Value::Object(choice)) => {
                let name = choice
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .filter(|_| choice.get("type").and_then(Value::as_str) == Some("function"))
                    .ok_or("tool_choice must name a function: {\"type\":\"function\",\"function\":{\"name\":...}}")?;
                ToolChoice::Named(name.to_owned())
            }
            Some(_) => return Err("tool_choice must be a string or an object".to_owned()),
        };
        let tools = match tools {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Array(tools)) => tools,
            Some(_) => return Err("tools must be an array".to_owned()),
        };
        if tools.is_empty() {
            return Ok(None);
        }
        if tools.len() > MAX_TOOLS {
            return Err(format!("tools may contain at most {MAX_TOOLS} entries"));
        }
        let mut defs = Vec::with_capacity(tools.len());
        for (index, tool) in tools.iter().enumerate() {
            let at = format!("tools[{index}]");
            if tool.get("type").and_then(Value::as_str) != Some("function") {
                return Err(format!("{at}.type must be 'function'"));
            }
            let function = tool
                .get("function")
                .and_then(Value::as_object)
                .ok_or(format!("{at}.function must be an object"))?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| valid_tool_name(name))
                .ok_or(format!(
                    "{at}.function.name must be 1-64 letters, digits, '_', '-' or '.'"
                ))?;
            if defs.iter().any(|def: &ToolDef| def.name == name) {
                return Err(format!("{at}.function.name '{name}' is duplicated"));
            }
            let description = match function.get("description") {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(_) => return Err(format!("{at}.function.description must be a string")),
            };
            let parameters = match function.get("parameters") {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(Value::Object(schema)) => Value::Object(schema.clone()),
                Some(_) => return Err(format!("{at}.function.parameters must be an object")),
            };
            defs.push(ToolDef {
                name: name.to_owned(),
                description,
                parameters,
            });
        }
        if let ToolChoice::Named(name) = &choice {
            if !defs.iter().any(|def| &def.name == name) {
                return Err(format!("tool_choice names unknown tool '{name}'"));
            }
        }
        Ok(Some(Self {
            tools: defs,
            choice,
            parallel: parallel.unwrap_or(true),
        }))
    }

    /// Tools to offer the provider: those `allowed` for this key, then as
    /// many as fit the catalog limit. The registry is the client's own list;
    /// the gateway never adds a tool. When tools must be left out, the named
    /// choice and tools already called in this conversation stay first, then
    /// the client's order decides. `Err` when the client requires a tool
    /// that this key may not use.
    pub(crate) fn select(
        mut self,
        allowed: Option<&[String]>,
        messages: &[crate::memory::ChatMessage],
    ) -> Result<(Option<Self>, ToolSelection), String> {
        let mut selection = ToolSelection {
            offered: self.tools.len(),
            ..ToolSelection::default()
        };
        if let Some(allowed) = allowed {
            self.tools
                .retain(|tool| allowed.iter().any(|name| name == &tool.name));
            selection.not_allowed = selection.offered - self.tools.len();
            match &self.choice {
                ToolChoice::Named(name) if !self.knows(name) => {
                    return Err(format!("the API key is not allowed to use tool '{name}'"));
                }
                ToolChoice::Required if self.tools.is_empty() => {
                    return Err("the API key is not allowed to use any offered tool".to_owned());
                }
                _ => {}
            }
            if self.tools.is_empty() {
                return Ok((None, selection));
            }
        }
        while self.tools.len() > 1
            && crate::context::estimate_message_tokens(&self.protocol()) > CATALOG_TOKEN_LIMIT
        {
            let needed = |tool: &ToolDef| {
                matches!(&self.choice, ToolChoice::Named(name) if name == &tool.name)
                    || already_called(&tool.name, messages)
            };
            let drop = self
                .tools
                .iter()
                .rposition(|tool| !needed(tool))
                .unwrap_or(self.tools.len() - 1);
            self.tools.remove(drop);
            selection.over_budget += 1;
        }
        selection.notes_dropped = self.render_protocol(true).len() > CATALOG_SOFT_LIMIT;
        Ok((Some(self), selection))
    }

    pub(crate) fn len(&self) -> usize {
        self.tools.len()
    }

    /// The catalog for a provider whose input is capped (#2129): when the
    /// rendered protocol is over `max_chars`, leave out the tools models
    /// call least (by `usage`), the largest first among equals, never the
    /// named choice or a tool this conversation already called. Shell, file
    /// and search tools go last: a tool that was left out is never called,
    /// so its count alone would keep it out for good (#2325). A provider with a 31,000-character limit otherwise spends
    /// 12k on tools a coding step never uses, has no room left to keep the
    /// files it just read, and the client re-reads them in a loop.
    /// `None` when the catalog already fits; otherwise the reduced set and
    /// how many tools it left out.
    pub(crate) fn within_chars(
        &self,
        max_chars: usize,
        messages: &[crate::memory::ChatMessage],
        usage: &ToolUsage,
    ) -> Option<(Self, usize)> {
        if self.protocol().len() <= max_chars {
            return None;
        }
        let mut reduced = self.clone();
        let mut dropped = 0;
        while reduced.tools.len() > 1 && reduced.protocol().len() > max_chars {
            let needed = |tool: &ToolDef| {
                matches!(&reduced.choice, ToolChoice::Named(name) if name == &tool.name)
                    || already_called(&tool.name, messages)
            };
            let full = reduced.protocol().len();
            let cost = |index: usize| {
                let mut without = reduced.clone();
                without.tools.remove(index);
                full.saturating_sub(without.protocol().len())
            };
            // Least used first; among equally used, the largest.
            let Some(largest) = (0..reduced.tools.len())
                .filter(|&index| !needed(&reduced.tools[index]))
                .map(|index| {
                    let name = &reduced.tools[index].name;
                    let working = crate::tool_compaction::is_working_tool(name);
                    (index, working, usage.count(name), cost(index))
                })
                .min_by(|a, b| a.1.cmp(&b.1).then(a.2.total_cmp(&b.2)).then(b.3.cmp(&a.3)))
                .map(|(index, ..)| index)
            else {
                break;
            };
            reduced.tools.remove(largest);
            dropped += 1;
        }
        (dropped > 0).then_some((reduced, dropped))
    }

    fn knows(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name == name)
    }

    /// The protocol placed in front of the provider prompt. It sits outside
    /// the escaped transcript, so its JSON examples reach the model verbatim.
    pub(crate) fn protocol(&self) -> String {
        let full = self.render_protocol(true);
        if full.len() <= CATALOG_SOFT_LIMIT {
            full
        } else {
            self.render_protocol(false)
        }
    }

    fn render_protocol(&self, param_descriptions: bool) -> String {
        let mut out = String::from(
            "TOOLS_BEGIN\n\
             The user's app offers the tools listed below. They are in addition to your own \
             tools: the app runs them on the user's machine, which your own tools, browsing, \
             code execution and connectors cannot reach. When you call one, the app runs it \
             and sends the result back in the next message.\n\
             To call a tool, end your answer with one fenced block per call, exactly in \
             this form:\n\
             ```tool_call\n\
             {\"name\": \"TOOL_NAME\", \"arguments\": {\"PARAMETER\": \"VALUE\"}}\n\
             ```\n\
             The block must hold one JSON object with \"name\" and \"arguments\" (a JSON \
             object matching the parameters). Write nothing after the blocks; wait for the \
             results. When no tool is needed, answer normally with no tool_call block.\n",
        );
        if !self.parallel {
            out.push_str("Call at most one tool per answer.\n");
        }
        match &self.choice {
            ToolChoice::Auto => {}
            ToolChoice::Required => out.push_str("You must call at least one tool now.\n"),
            ToolChoice::Named(name) => {
                out.push_str("You must call the tool `");
                out.push_str(name);
                out.push_str("` now.\n");
            }
        }
        out.push_str("Tools (a `?` marks an optional parameter):\n");
        for tool in &self.tools {
            out.push_str("- ");
            out.push_str(&tool.name);
            out.push('(');
            let params = parameters(&tool.parameters);
            for (index, param) in params.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&param.name);
                if !param.required {
                    out.push('?');
                }
                out.push_str(": ");
                out.push_str(&param.kind);
            }
            out.push(')');
            if INTERFACE_IN_DESCRIPTION.contains(&tool.name.as_str()) {
                out.push_str(":\n");
                out.push_str(&interface_description(&tool.description));
            } else {
                let description = summary(&tool.description, TOOL_DESCRIPTION_CHARS);
                if !description.is_empty() {
                    out.push_str(": ");
                    out.push_str(&description);
                }
                out.push('\n');
            }
            if needs_full_schema(&tool.parameters) {
                out.push_str("    JSON schema: ");
                out.push_str(&tool.parameters.to_string());
                out.push('\n');
            }
            if param_descriptions {
                for param in &params {
                    let description = summary(&param.description, PARAM_DESCRIPTION_CHARS);
                    if !description.is_empty() {
                        out.push_str("    ");
                        out.push_str(&param.name);
                        out.push_str(": ");
                        out.push_str(&description);
                        out.push('\n');
                    }
                }
            }
        }
        out.push_str("TOOLS_END\n");
        out
    }

    /// Find the model's tool calls in a finished answer.
    pub(crate) fn parse_reply(&self, answer: &str) -> ToolReply {
        let blocks = fenced_blocks(answer);
        let mut calls = Vec::new();
        let mut spans = Vec::new();
        let mut repaired_any = false;
        for block in &blocks {
            let labelled = block.language == FENCE_LANGUAGE;
            let candidate = labelled || matches!(block.language.as_str(), "" | "json" | "tool");
            if !candidate {
                continue;
            }
            match parse_call(&block.body) {
                Some((name, arguments, repaired)) if self.knows(&name) => {
                    if repaired {
                        repaired_any = true;
                    }
                    calls.push(ToolCall {
                        id: new_call_id(),
                        name,
                        arguments,
                        ordinal: calls.len() as u32,
                    });
                    spans.push((block.start, block.end));
                }
                Some(_) if labelled => {
                    return ToolReply::Invalid {
                        reason: "unknown_tool",
                    }
                }
                None if labelled => {
                    return ToolReply::Invalid {
                        reason: "malformed_call",
                    }
                }
                // An ordinary JSON code block in an answer.
                _ => {}
            }
        }
        if calls.is_empty() {
            return ToolReply::Text;
        }
        if !self.parallel {
            calls.truncate(1);
        }
        let mut text = String::new();
        let mut at = 0;
        for (start, end) in spans {
            text.push_str(&answer[at..start]);
            at = end;
        }
        text.push_str(&answer[at..]);
        ToolReply::Calls {
            text: text.trim().to_owned(),
            calls,
            repaired: repaired_any,
        }
    }
}

/// The provider prompt with the tool protocol in front, in the translation
/// variant chosen for this attempt (#2164), or unchanged for a text request.
pub(crate) fn with_protocol_variant(
    variant: crate::translation_policy::HarnessVariant,
    tools: Option<&ToolSet>,
    prompt: String,
    agent_turn: bool,
) -> String {
    crate::conversation_harness::render_with(variant, tools, prompt, agent_turn)
}

/// The transcript form of an assistant turn that called tools. Used both for
/// the answer the gateway stores and for history the client sends back, so
/// the two stay identical.
pub(crate) fn render_assistant_turn(text: &str, calls: &[ToolCall]) -> String {
    let mut out = text.trim().to_owned();
    for call in calls {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let call = serde_json::json!({ "name": call.name, "arguments": call.arguments });
        out.push_str("```");
        out.push_str(FENCE_LANGUAGE);
        out.push('\n');
        out.push_str(&call.to_string());
        out.push_str("\n```");
    }
    out
}

/// The transcript form of a tool result.
pub(crate) fn render_tool_result(name: Option<&str>, content: &str) -> String {
    match name {
        Some(name) => format!("Result of tool `{name}`:\n{content}"),
        None => format!("Tool result:\n{content}"),
    }
}

fn new_call_id() -> String {
    format!("call_{}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

struct Param {
    name: String,
    kind: String,
    required: bool,
    description: String,
}

fn parameters(schema: &Value) -> Vec<Param> {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .iter()
                .map(|(name, property)| Param {
                    name: name.clone(),
                    kind: type_label(property),
                    required: required.contains(&name.as_str()),
                    description: property
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Schema keywords the signature form cannot express. A tool that uses one
/// also gets its full JSON schema, so no constraint is lost.
const UNLABELLED_KEYWORDS: &[&str] = &[
    "$ref",
    "allOf",
    "not",
    "if",
    "patternProperties",
    "prefixItems",
    "dependentRequired",
    "dependentSchemas",
    "propertyNames",
    "contains",
];

fn needs_full_schema(schema: &Value) -> bool {
    match schema {
        Value::Object(map) => map.iter().any(|(key, value)| {
            UNLABELLED_KEYWORDS.contains(&key.as_str())
                || match key.as_str() {
                    // Property names are data, not keywords.
                    "properties" | "$defs" | "definitions" => value
                        .as_object()
                        .is_some_and(|properties| properties.values().any(needs_full_schema)),
                    "enum" | "const" | "default" | "examples" | "required" => false,
                    _ => needs_full_schema(value),
                }
        }),
        Value::Array(items) => items.iter().any(needs_full_schema),
        _ => false,
    }
}

/// Constraints that decide whether an argument is valid, in short form.
fn constraints(schema: &Value) -> String {
    let mut notes = Vec::new();
    for (key, label) in [
        ("minimum", "min"),
        ("exclusiveMinimum", "above"),
        ("maximum", "max"),
        ("exclusiveMaximum", "below"),
        ("multipleOf", "multiple of"),
        ("minLength", "min length"),
        ("maxLength", "max length"),
        ("minItems", "min items"),
        ("maxItems", "max items"),
        ("minProperties", "min properties"),
        ("maxProperties", "max properties"),
        ("pattern", "pattern"),
        ("format", "format"),
    ] {
        // Generators add the safe-integer range to every integer.
        let value = schema
            .get(key)
            .filter(|value| value.as_i64().map(i64::abs) != Some(9_007_199_254_740_991));
        match value {
            Some(Value::String(text)) => notes.push(format!("{label} {text}")),
            Some(value @ Value::Number(_)) => notes.push(format!("{label} {value}")),
            _ => {}
        }
    }
    if schema.get("uniqueItems") == Some(&Value::Bool(true)) {
        notes.push("unique items".to_owned());
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", notes.join(", "))
    }
}

/// A TypeScript-like label for a JSON schema. Complete: every enum value,
/// nested field, optional marker and constraint is shown.
fn type_label(schema: &Value) -> String {
    if let Some(value) = schema.get("const") {
        return value.to_string();
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("|");
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(options) = schema.get(key).and_then(Value::as_array) {
            return options.iter().map(type_label).collect::<Vec<_>>().join("|");
        }
    }
    let base = match schema.get("type") {
        Some(Value::String(kind)) => match kind.as_str() {
            "array" => {
                let item = schema
                    .get("items")
                    .map(type_label)
                    .unwrap_or_else(|| "any".to_owned());
                if item.contains('|') || item.contains('[') {
                    format!("({item})[]")
                } else {
                    format!("{item}[]")
                }
            }
            "object" => {
                let fields: Vec<String> = parameters(schema)
                    .into_iter()
                    .map(|field| {
                        let optional = if field.required { "" } else { "?" };
                        format!("{}{optional}: {}", field.name, field.kind)
                    })
                    .collect();
                match (fields.is_empty(), schema.get("additionalProperties")) {
                    (true, Some(values @ Value::Object(_))) => {
                        format!("{{[key]: {}}}", type_label(values))
                    }
                    (true, _) => "object".to_owned(),
                    (false, _) => format!("{{{}}}", fields.join(", ")),
                }
            }
            other => other.to_owned(),
        },
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "any".to_owned(),
    };
    format!("{base}{}", constraints(schema))
}

/// First paragraph, whitespace collapsed, cut at a sentence end or a char
/// limit.
fn summary(text: &str, limit: usize) -> String {
    let paragraph = text.trim().split("\n\n").next().unwrap_or_default();
    let collapsed = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(limit).collect();
    match cut.rfind(". ") {
        Some(end) if end > limit / 3 => cut[..=end].to_owned(),
        _ => format!("{}...", cut.trim_end()),
    }
}

/// The whole description, indented so that a listed name does not read as an
/// entry of the gateway's own catalog. Cut at a line end, and says so.
fn interface_description(text: &str) -> String {
    let mut out = String::new();
    let mut used = 0;
    let mut lines = text.lines().map(str::trim_end).filter(|l| !l.is_empty());
    while let Some(line) = lines.next() {
        used += line.chars().count() + 1;
        if used > INTERFACE_DESCRIPTION_CHARS {
            let left = lines.count() + 1;
            out.push_str(&format!("    [... {left} more lines left out ...]\n"));
            break;
        }
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

struct Block {
    language: String,
    body: String,
    start: usize,
    end: usize,
}

/// Tags of the `<tool_call>{...}</tool_call>` call format (Hermes/Qwen).
const TAG_OPEN: &str = "<tool_call>";
const TAG_CLOSE: &str = "</tool_call>";

/// Fenced code blocks, and `<tool_call>` blocks that start a line, with their
/// byte span (opening line through the closing line).
fn fenced_blocks(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut open: Option<(usize, String, String, usize)> = None; // start, fence, language, body start
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let trimmed = line.trim();
        match &open {
            None if trimmed.starts_with(TAG_OPEN) => {
                // Qwen models are trained on `<tool_call>{...}</tool_call>`
                // and have answered with one such call before a fenced one;
                // it is a labelled call, in order with the fenced ones.
                let after = line_start + (line.len() - line.trim_start().len()) + TAG_OPEN.len();
                if let Some(close) = text[after..offset].find(TAG_CLOSE) {
                    blocks.push(Block {
                        language: FENCE_LANGUAGE.to_owned(),
                        body: text[after..after + close].to_owned(),
                        start: line_start,
                        end: offset,
                    });
                } else {
                    open = Some((
                        line_start,
                        TAG_CLOSE.to_owned(),
                        FENCE_LANGUAGE.to_owned(),
                        after,
                    ));
                }
            }
            None => {
                let ticks = trimmed.bytes().take_while(|b| *b == b'`').count();
                if ticks >= 3 {
                    let language = trimmed[ticks..].trim().to_ascii_lowercase();
                    if !language.contains('`') {
                        open = Some((line_start, "`".repeat(ticks), language, offset));
                    }
                } else if let Some(at) = mid_line_call_fence(line) {
                    // Qwen has glued the call's fence to a sentence before it
                    // ("...exists.```tool_call"). Only the call language opens
                    // mid-line; the text before the fence stays text.
                    open = Some((
                        line_start + at,
                        "```".to_owned(),
                        FENCE_LANGUAGE.to_owned(),
                        offset,
                    ));
                }
            }
            Some((start, fence, language, body_start)) if fence == TAG_CLOSE => {
                if let Some(close) = line.find(TAG_CLOSE) {
                    blocks.push(Block {
                        language: language.clone(),
                        body: text[*body_start..line_start + close].to_owned(),
                        start: *start,
                        end: offset,
                    });
                    open = None;
                }
            }
            Some((start, fence, language, body_start)) => {
                if trimmed.starts_with(fence.as_str()) && trimmed.bytes().all(|b| b == b'`') {
                    blocks.push(Block {
                        language: language.clone(),
                        body: text[*body_start..line_start].to_owned(),
                        start: *start,
                        end: offset,
                    });
                    open = None;
                }
            }
        }
    }
    // Meta AI has ended an answer right after a complete call, without the
    // closing fence. The body still has to parse as a call; a cut-off one is
    // reported as malformed, not delivered as text.
    if let Some((start, _, language, body_start)) = open {
        if language == FENCE_LANGUAGE {
            blocks.push(Block {
                language,
                body: text[body_start..].to_owned(),
                start,
                end: text.len(),
            });
        }
    }
    blocks
}

/// Byte offset of a `tool_call` opening fence that ends a line after other
/// text, e.g. "Done.```tool_call".
fn mid_line_call_fence(line: &str) -> Option<usize> {
    let fence = format!("```{FENCE_LANGUAGE}");
    let lower = line.to_ascii_lowercase();
    let at = lower.rfind(&fence)?;
    let before = &line[..at];
    (lower[at + fence.len()..].trim().is_empty()
        && !before.trim().is_empty()
        && !before.ends_with('`'))
    .then_some(at)
}

/// `(name, arguments object)` from a block body; tolerant of HTML entities a
/// provider transcript may have introduced and of `parameters`/`args` keys.
fn parse_call(body: &str) -> Option<(String, Value, bool)> {
    let (value, repaired) = parse_first_value(body.trim())
        .or_else(|| parse_first_value(unescape_entities(body.trim()).as_str()))?;
    let object = value.as_object()?;
    let name = object.get("name")?.as_str()?.trim().to_owned();
    if !valid_tool_name(&name) {
        return None;
    }
    let arguments = ["arguments", "parameters", "args"]
        .iter()
        .find_map(|key| object.get(*key))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let arguments = match arguments {
        Value::Object(_) => arguments,
        Value::String(text) => match serde_json::from_str::<Value>(&text).ok()? {
            object @ Value::Object(_) => object,
            _ => return None,
        },
        Value::Null => Value::Object(Map::new()),
        _ => return None,
    };
    Some((name, arguments, repaired))
}

/// First JSON value in `text`; accepts only whitespace plus `}` / `]` after
/// it, so one complete object with extra closing brackets is repaired while
/// any other trailing text stays malformed.
fn parse_first_value(text: &str) -> Option<(Value, bool)> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    let rest = &text[stream.byte_offset()..];
    if rest.trim().chars().all(|c| c == '}' || c == ']') {
        Some((value, !rest.trim().is_empty()))
    } else {
        None
    }
}

fn unescape_entities(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog_tool(name: &str, description_chars: usize, params: usize) -> Value {
        let properties: serde_json::Map<String, Value> = (0..params)
            .map(|i| {
                (
                    format!("p{i}"),
                    json!({"type": "string", "description": "x".repeat(100)}),
                )
            })
            .collect();
        json!({"type": "function", "function": {
            "name": name,
            "description": "d".repeat(description_chars),
            "parameters": {"type": "object", "properties": properties},
        }})
    }

    #[test]
    fn a_capped_provider_gets_the_largest_tools_left_out_first() {
        let tools = json!([
            catalog_tool("read", 200, 2),
            catalog_tool("automation_create", 320, 30),
            catalog_tool("edit", 300, 3),
            catalog_tool("generate_video", 320, 12),
            catalog_tool("shell", 300, 3),
        ]);
        let set = ToolSet::from_request(Some(&tools), None, None)
            .unwrap()
            .unwrap();
        let full = set.protocol().len();
        assert!(
            set.within_chars(full, &[], &ToolUsage::default()).is_none(),
            "fits: unchanged"
        );

        let (reduced, dropped) = set
            .within_chars(full / 2, &[], &ToolUsage::default())
            .unwrap();
        let names: Vec<&str> = reduced.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(!names.contains(&"automation_create"), "{names:?}");
        assert!(names.contains(&"read") && names.contains(&"edit") && names.contains(&"shell"));
        assert_eq!(dropped, 5 - names.len());
        assert!(reduced.protocol().len() <= full / 2);

        // A tool the conversation already called, and a named choice, stay.
        let history = vec![crate::memory::ChatMessage {
            role: "assistant".to_owned(),
            content: "{\"name\":\"automation_create\",\"arguments\":{}}".to_owned(),
        }];
        let (kept, _) = set
            .within_chars(full / 2, &history, &ToolUsage::default())
            .unwrap();
        assert!(kept.knows("automation_create"));
        let named = ToolSet::from_request(
            Some(&tools),
            Some(&json!({"type": "function", "function": {"name": "generate_video"}})),
            None,
        )
        .unwrap()
        .unwrap();
        let (kept, _) = named
            .within_chars(full / 3, &[], &ToolUsage::default())
            .unwrap();
        assert!(kept.knows("generate_video"));
        // Never below one tool.
        let (one, _) = set.within_chars(10, &[], &ToolUsage::default()).unwrap();
        assert_eq!(one.len(), 1);
    }

    #[test]
    fn tools_models_call_are_kept_before_larger_unused_ones() {
        let tools = json!([
            catalog_tool("diagram", 300, 8),
            catalog_tool("automation_pause", 40, 1),
            catalog_tool("automation_list", 40, 1),
            catalog_tool("read", 200, 2),
        ]);
        let set = ToolSet::from_request(Some(&tools), None, None)
            .unwrap()
            .unwrap();
        // Exactly the room left once the two small unused tools are out.
        let core = json!([
            catalog_tool("diagram", 300, 8),
            catalog_tool("read", 200, 2)
        ]);
        let budget = ToolSet::from_request(Some(&core), None, None)
            .unwrap()
            .unwrap()
            .protocol()
            .len();
        // Without usage the largest (diagram) goes first.
        let (cold, _) = set
            .within_chars(budget, &[], &ToolUsage::default())
            .unwrap();
        assert!(!cold.knows("diagram"));
        // Once models are seen calling it, the unused tools go instead.
        let usage = ToolUsage::default();
        usage.seed(
            &[(vec!["diagram".to_owned(), "read".to_owned()], 0)],
            7 * 86_400_000,
        );
        assert_eq!(usage.count("diagram"), 0.5);
        let (warm, dropped) = set.within_chars(budget, &[], &usage).unwrap();
        assert!(warm.knows("diagram") && warm.knows("read"), "{dropped}");
        assert_eq!(dropped, 2);
        usage.record(["automation_list"]);
        assert_eq!(usage.count("automation_list"), 1.0);
    }

    #[test]
    fn shell_file_and_search_tools_are_left_out_last() {
        // The largest, and never called because never offered (#2325).
        let tools = json!([
            catalog_tool("clarify", 300, 4),
            catalog_tool("search_files", 320, 8),
            catalog_tool("terminal", 320, 10),
            catalog_tool("web_search", 200, 2),
        ]);
        let set = ToolSet::from_request(Some(&tools), None, None)
            .unwrap()
            .unwrap();
        let usage = ToolUsage::default();
        usage.record(["clarify", "web_search"]);
        let (reduced, dropped) = set
            .within_chars(set.protocol().len() * 3 / 4, &[], &usage)
            .unwrap();
        assert!(reduced.knows("terminal") && reduced.knows("search_files"));
        assert!(dropped > 0);
    }

    #[test]
    fn a_tool_list_in_a_description_is_kept_up_to_a_limit() {
        let listing = |rows: usize| {
            let rows: String = (0..rows)
                .map(|n| format!("- mcp__x__tool_{n}: Does one thing.\n"))
                .collect();
            let tools = json!([{"type": "function", "function": {
                "name": "tool_search",
                "description": format!("Search more tools.\n\nListed below:\n\n{rows}"),
                "parameters": {"type": "object", "properties": {}}
            }}]);
            ToolSet::from_request(Some(&tools), None, None)
                .unwrap()
                .unwrap()
                .protocol()
        };
        let small = listing(3);
        assert!(small.contains(
            "- tool_search():\n    Search more tools.\n    Listed below:\n    - mcp__x__tool_0: Does one thing.\n"
        ));
        assert!(!small.contains("left out"));
        let large = listing(500);
        assert!(large.len() < 8_000, "{}", large.len());
        assert!(large.contains(" more lines left out ...]\nTOOLS_END"));
    }

    fn opencode_like() -> ToolSet {
        ToolSet::from_request(
            Some(&json!([
                {"type": "function", "function": {
                    "name": "bash",
                    "description": "Executes a given bash command in a persistent shell session.\n\nLong usage notes follow here.",
                    "parameters": {"type": "object", "properties": {
                        "command": {"type": "string", "description": "The command to execute"},
                        "timeout": {"type": "number", "description": "Optional timeout in milliseconds"}
                    }, "required": ["command"]}
                }},
                {"type": "function", "function": {
                    "name": "read",
                    "description": "Reads a file from the local filesystem.",
                    "parameters": {"type": "object", "properties": {
                        "filePath": {"type": "string"},
                        "mode": {"type": "string", "enum": ["text", "binary"]},
                        "lines": {"type": "array", "items": {"type": "integer"}}
                    }, "required": ["filePath"]}
                }}
            ])),
            None,
            None,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_call_without_its_closing_fence_is_still_a_call() {
        let tools = opencode_like();
        let answer = "Reading it.\n```tool_call\n{\"name\": \"read\", \"arguments\": {\"filePath\": \"a.py\"}}";
        let ToolReply::Calls { text, calls, .. } = tools.parse_reply(answer) else {
            panic!("unclosed call was not recognized");
        };
        assert_eq!(text, "Reading it.");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments, json!({"filePath": "a.py"}));
        // A call that was cut off never runs and is never shown as an answer.
        assert_eq!(
            tools.parse_reply("```tool_call\n{\"name\": \"read\", \"argum"),
            ToolReply::Invalid {
                reason: "malformed_call"
            }
        );
        // An unclosed ordinary block stays text.
        assert_eq!(
            tools.parse_reply("```json\n{\"name\": \"read\", \"arguments\": {}}"),
            ToolReply::Text
        );
    }

    #[test]
    fn capability_registry_is_empty_without_request_declared_tools() {
        let registry = CapabilityRegistry::from_tool_set(None);
        assert!(registry.is_empty());
        assert!(registry.capabilities().is_empty());
    }

    #[test]
    fn capability_registry_is_sorted_and_preserves_schema_and_execution_boundary() {
        let tools = json!([
            {"type":"function","function":{"name":"zeta","description":"last","parameters":{"type":"object","properties":{"z":{"type":"string"}}}}},
            {"type":"function","function":{"name":"alpha","description":"first","parameters":{"type":"object","required":["x"],"properties":{"x":{"type":"integer"}}}}}
        ]);
        let set = ToolSet::from_request(Some(&tools), None, None)
            .unwrap()
            .unwrap();
        let registry = CapabilityRegistry::from_tool_set(Some(&set));
        let entries = registry.capabilities();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
        assert_eq!(entries[0].description, "first");
        assert_eq!(entries[0].parameters["required"], json!(["x"]));
        assert_eq!(
            entries[0].authorization,
            CapabilityAuthorization::ClientDeclared
        );
        assert_eq!(entries[0].execution_owner, CapabilityExecutionOwner::Client);
        assert_eq!(
            entries[0].protocol,
            CapabilityProtocol::OpenAiCompatibleTextFenceV1
        );
    }

    #[test]
    fn capability_registry_is_deterministic_for_different_input_order() {
        let a = json!([
            {"type":"function","function":{"name":"beta","parameters":{"type":"object"}}},
            {"type":"function","function":{"name":"alpha","parameters":{"type":"object"}}}
        ]);
        let b = json!([
            {"type":"function","function":{"name":"alpha","parameters":{"type":"object"}}},
            {"type":"function","function":{"name":"beta","parameters":{"type":"object"}}}
        ]);
        let first = ToolSet::from_request(Some(&a), None, None)
            .unwrap()
            .unwrap();
        let second = ToolSet::from_request(Some(&b), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            CapabilityRegistry::from_tool_set(Some(&first)),
            CapabilityRegistry::from_tool_set(Some(&second))
        );
    }

    #[test]
    fn protocol_lists_compact_signatures_and_first_paragraphs() {
        let protocol = opencode_like().protocol();
        assert!(protocol.starts_with("TOOLS_BEGIN\n"));
        assert!(protocol.ends_with("TOOLS_END\n"));
        assert!(protocol.contains(
            "- bash(command: string, timeout?: number): Executes a given bash command in a persistent shell session.\n"
        ));
        assert!(protocol.contains("    command: The command to execute\n"));
        assert!(!protocol.contains("Long usage notes"));
        assert!(protocol
            .contains("- read(filePath: string, mode?: \"text\"|\"binary\", lines?: integer[])"));
        assert!(protocol.contains("```tool_call\n{\"name\": \"TOOL_NAME\""));
    }

    #[test]
    fn oversized_catalog_drops_parameter_descriptions() {
        let tools: Vec<Value> = (0..60)
            .map(|i| {
                json!({"type": "function", "function": {
                    "name": format!("tool_{i}"),
                    "description": "d".repeat(300),
                    "parameters": {"type": "object", "properties": {
                        "a": {"type": "string", "description": "x".repeat(100)}
                    }}
                }})
            })
            .collect();
        let set = ToolSet::from_request(Some(&Value::Array(tools)), None, None)
            .unwrap()
            .unwrap();
        let protocol = set.protocol();
        assert!(!protocol.contains(&"x".repeat(100)));
        assert!(protocol.contains("- tool_59(a?: string)"));
    }

    #[test]
    fn choice_none_or_no_tools_is_a_text_request() {
        let tools = json!([{"type": "function", "function": {"name": "bash"}}]);
        assert!(
            ToolSet::from_request(Some(&tools), Some(&json!("none")), None)
                .unwrap()
                .is_none()
        );
        assert!(ToolSet::from_request(Some(&json!([])), None, None)
            .unwrap()
            .is_none());
        assert!(ToolSet::from_request(None, None, None).unwrap().is_none());
    }

    #[test]
    fn invalid_tool_definitions_are_rejected_with_their_position() {
        let cases = [
            (json!([{"type": "retrieval"}]), "tools[0].type"),
            (json!([{"type": "function"}]), "tools[0].function"),
            (
                json!([{"type": "function", "function": {"name": "a b"}}]),
                "tools[0].function.name",
            ),
            (
                json!([{"type": "function", "function": {"name": "a"}}, {"type": "function", "function": {"name": "a"}}]),
                "duplicated",
            ),
            (
                json!([{"type": "function", "function": {"name": "a", "parameters": []}}]),
                "parameters",
            ),
        ];
        for (tools, expected) in cases {
            let error = ToolSet::from_request(Some(&tools), None, None).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        let tools = json!([{"type": "function", "function": {"name": "a"}}]);
        let named = json!({"type": "function", "function": {"name": "b"}});
        assert!(ToolSet::from_request(Some(&tools), Some(&named), None)
            .unwrap_err()
            .contains("unknown tool"));
    }

    #[test]
    fn named_and_required_choices_and_serial_calls_shape_the_protocol() {
        let tools = json!([{"type": "function", "function": {"name": "bash"}}]);
        let named = json!({"type": "function", "function": {"name": "bash"}});
        let set = ToolSet::from_request(Some(&tools), Some(&named), Some(false))
            .unwrap()
            .unwrap();
        let protocol = set.protocol();
        assert!(protocol.contains("You must call the tool `bash` now."));
        assert!(protocol.contains("Call at most one tool per answer."));
        let required = ToolSet::from_request(Some(&tools), Some(&json!("required")), None)
            .unwrap()
            .unwrap();
        assert!(required
            .protocol()
            .contains("You must call at least one tool now."));
    }

    #[test]
    fn a_call_fence_glued_to_a_sentence_still_opens_a_call() {
        let tools = json!([{"type": "function", "function": {"name": "read"}}]);
        let set = ToolSet::from_request(Some(&tools), None, None)
            .unwrap()
            .unwrap();
        let answer = "Tool read does not exists.```tool_call\n{\"name\": \"read\", \"arguments\": {\"path\": \"a.py\"}}\n```\n\n`qwen-s1-r2`";
        match set.parse_reply(answer) {
            ToolReply::Calls { calls, .. } => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "read");
            }
            other => panic!("expected a call, got {other:?}"),
        }
        // Only the call language opens mid-line.
        assert!(matches!(
            set.parse_reply("See this.```rust\nfn main() {}\n```"),
            ToolReply::Text
        ));
    }

    #[test]
    fn a_tagged_call_before_a_fenced_call_is_parsed_in_order() {
        let definitions = json!([{"type": "function", "function": {"name": "shell"}}]);
        let tools = ToolSet::from_request(Some(&definitions), None, Some(true))
            .unwrap()
            .unwrap();
        // Live shape (Qwen, 2026-12-27): a tagged call, then a fenced one.
        let answer = "<tool_call>\n{\"name\": \"shell\", \"arguments\": {\"command\": \"rm a.diff\"}}\n</tool_call>\n\n```tool_call\n{\"name\": \"shell\", \"arguments\": {\"command\": \"cargo test\"}}\n```";
        match tools.parse_reply(answer) {
            ToolReply::Calls { text, calls, .. } => {
                assert_eq!(text, "");
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].arguments["command"], "rm a.diff");
                assert_eq!(calls[1].arguments["command"], "cargo test");
            }
            other => panic!("{other:?}"),
        }
        // One line, and a mention inside prose that stays text.
        let one_line = "Removing it.\n<tool_call>{\"name\": \"shell\", \"arguments\": {\"command\": \"rm a.diff\"}}</tool_call>";
        assert!(
            matches!(tools.parse_reply(one_line), ToolReply::Calls { ref calls, .. } if calls.len() == 1)
        );
        let prose = "Models sometimes write <tool_call> tags in text.";
        assert!(matches!(tools.parse_reply(prose), ToolReply::Text));
        // An unknown tool in a tagged call is rejected like a fenced one.
        let unknown = "<tool_call>\n{\"name\": \"nope\", \"arguments\": {}}\n</tool_call>";
        assert!(matches!(
            tools.parse_reply(unknown),
            ToolReply::Invalid {
                reason: "unknown_tool"
            }
        ));
    }

    #[test]
    fn parses_calls_and_keeps_surrounding_text() {
        let answer = "I'll look first.\n\n```tool_call\n{\"name\": \"bash\", \"arguments\": {\"command\": \"ls -la\"}}\n```\n```tool_call\n{\"name\":\"read\",\"arguments\":{\"filePath\":\"a.rs\"}}\n```\n";
        let ToolReply::Calls { text, calls, .. } = opencode_like().parse_reply(answer) else {
            panic!("expected calls");
        };
        assert_eq!(text, "I'll look first.");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].arguments_json(), r#"{"command":"ls -la"}"#);
        assert_eq!((calls[0].ordinal, calls[1].ordinal), (0, 1));
        assert_eq!(calls[1].name, "read");
        assert!(calls[0].id.starts_with("call_") && calls[0].id != calls[1].id);
    }

    #[test]
    fn tolerates_json_fences_entities_string_arguments_and_alias_keys() {
        let set = opencode_like();
        for answer in [
            "```json\n{\"name\": \"bash\", \"arguments\": {\"command\": \"pwd\"}}\n```",
            "```tool_call\n{&quot;name&quot;: &quot;bash&quot;, &quot;arguments&quot;: {&quot;command&quot;: &quot;pwd&quot;}}\n```",
            "```tool_call\n{\"name\": \"bash\", \"arguments\": \"{\\\"command\\\": \\\"pwd\\\"}\"}\n```",
            "````tool_call\n{\"name\": \"bash\", \"parameters\": {\"command\": \"pwd\"}}\n````",
        ] {
            let ToolReply::Calls { calls, .. } = set.parse_reply(answer) else {
                panic!("expected a call in {answer}");
            };
            assert_eq!(calls[0].arguments_json(), r#"{"command":"pwd"}"#, "{answer}");
        }
    }

    #[test]
    fn ordinary_code_and_bad_calls_are_classified() {
        let set = opencode_like();
        assert_eq!(set.parse_reply("Just text."), ToolReply::Text);
        assert_eq!(
            set.parse_reply("```json\n{\"name\": \"value\", \"list\": [1]}\n```"),
            ToolReply::Text
        );
        assert_eq!(
            set.parse_reply("```rust\nfn main() {}\n```"),
            ToolReply::Text
        );
        assert_eq!(
            set.parse_reply("```tool_call\n{\"name\": \"rm_rf\", \"arguments\": {}}\n```"),
            ToolReply::Invalid {
                reason: "unknown_tool"
            }
        );
        assert_eq!(
            set.parse_reply("```tool_call\n{\"name\": \"bash\", \"arguments\": {\n```"),
            ToolReply::Invalid {
                reason: "malformed_call"
            }
        );
        assert_eq!(
            set.parse_reply("```tool_call\n{\"name\": \"bash\""),
            ToolReply::Invalid {
                reason: "malformed_call"
            }
        );
    }

    #[test]
    fn trailing_closing_brackets_are_repaired() {
        let set = opencode_like();
        for answer in [
            "```tool_call\n{\"name\": \"bash\", \"arguments\": {\"command\": \"pwd\"}}}\n```",
            "```tool_call\n{\"name\": \"bash\", \"arguments\": {\"command\": \"pwd\"}}}]\n```",
        ] {
            let ToolReply::Calls {
                calls, repaired, ..
            } = set.parse_reply(answer)
            else {
                panic!("expected a repaired call in {answer}");
            };
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "bash");
            assert_eq!(calls[0].arguments_json(), r#"{"command":"pwd"}"#);
            assert!(repaired);
        }
        assert_eq!(
            set.parse_reply("```tool_call\n{\"name\": \"bash\", \"arguments\": {\"command\": \"pwd\"}} oops\n```"),
            ToolReply::Invalid {
                reason: "malformed_call"
            }
        );
        assert_eq!(
            set.parse_reply("```tool_call\n{\"name\": \"bash\", \"arguments\": {"),
            ToolReply::Invalid {
                reason: "malformed_call"
            }
        );
    }

    #[test]
    fn serial_mode_keeps_only_the_first_call() {
        let tools = json!([{"type": "function", "function": {"name": "bash"}}]);
        let set = ToolSet::from_request(Some(&tools), None, Some(false))
            .unwrap()
            .unwrap();
        let answer = "```tool_call\n{\"name\":\"bash\",\"arguments\":{\"command\":\"a\"}}\n```\n```tool_call\n{\"name\":\"bash\",\"arguments\":{\"command\":\"b\"}}\n```";
        let ToolReply::Calls { calls, .. } = set.parse_reply(answer) else {
            panic!()
        };
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments_json(), r#"{"command":"a"}"#);
    }

    #[test]
    fn stored_and_replayed_assistant_turns_round_trip() {
        let set = opencode_like();
        let rendered = render_assistant_turn(
            "Checking.",
            &[ToolCall {
                id: "call_1".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({"command": "ls"}),
                ordinal: 0,
            }],
        );
        assert_eq!(
            rendered,
            "Checking.\n\n```tool_call\n{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}\n```"
        );
        let ToolReply::Calls { text, calls, .. } = set.parse_reply(&rendered) else {
            panic!()
        };
        assert_eq!(text, "Checking.");
        assert_eq!(calls[0].arguments_json(), r#"{"command":"ls"}"#);
        assert_eq!(
            render_tool_result(Some("bash"), "a\nb"),
            "Result of tool `bash`:\na\nb"
        );
    }

    fn tool(name: &str, parameters: Value) -> Value {
        json!({"type": "function", "function": {"name": name, "parameters": parameters}})
    }

    fn set(tools: Vec<Value>, choice: Option<Value>) -> ToolSet {
        ToolSet::from_request(Some(&json!(tools)), choice.as_ref(), None)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn schemas_are_shown_without_losing_values_fields_or_constraints() {
        let values: Vec<String> = (0..12).map(|n| format!("v{n}")).collect();
        let protocol = set(
            vec![tool(
                "edit",
                json!({"type": "object", "required": ["edits", "mode"], "properties": {
                    "mode": {"type": "string", "enum": values},
                    "edits": {"type": "array", "minItems": 1, "items": {
                        "type": "object", "required": ["at"], "properties": {
                            "at": {"type": "object", "required": ["line"], "properties": {
                                "line": {"type": "integer", "minimum": 1,
                                         "maximum": 9_007_199_254_740_991_i64},
                                "deep": {"type": "object", "properties": {
                                    "x": {"type": "string", "pattern": "^a"}}}}},
                            "note": {"type": "string"}}}}}}),
            )],
            None,
        )
        .protocol();
        for value in &values {
            assert!(protocol.contains(&format!("\"{value}\"")), "{protocol}");
        }
        assert!(
            protocol.contains(
                "edits: ({at: {line: integer [min 1], deep?: {x?: string [pattern ^a]}}, note?: string})[] [min items 1]"
            ),
            "{protocol}"
        );
        assert!(!protocol.contains("9007199254740991"));
        assert!(!protocol.contains("JSON schema:"));
    }

    #[test]
    fn a_schema_the_signature_cannot_express_is_sent_in_full() {
        let schema = json!({"type": "object", "properties": {"q": {"$ref": "#/$defs/Q"}},
            "$defs": {"Q": {"type": "string"}}});
        let protocol = set(vec![tool("find", schema.clone())], None).protocol();
        assert!(protocol.contains(&format!("JSON schema: {schema}")));
        // A parameter that happens to be called like a keyword is not one.
        let named = json!({"type": "object", "properties": {"not": {"type": "string"}}});
        assert!(!set(vec![tool("find", named)], None)
            .protocol()
            .contains("JSON schema:"));
    }

    #[test]
    fn only_tools_the_key_allows_are_offered() {
        let tools = || vec![tool("read", json!({})), tool("bash", json!({}))];
        let allow = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let (selected, report) = set(tools(), None)
            .select(Some(&allow(&["read", "other"])), &[])
            .unwrap();
        let selected = selected.unwrap();
        assert!(!selected.protocol().contains("bash("));
        assert_eq!((report.offered, report.not_allowed), (2, 1));
        // A call of a withheld tool is not a client call.
        assert_eq!(
            selected.parse_reply("```tool_call\n{\"name\":\"bash\",\"arguments\":{}}\n```"),
            ToolReply::Invalid {
                reason: "unknown_tool"
            }
        );
        // None allowed: a text request, unless the client requires a tool.
        assert!(set(tools(), None)
            .select(Some(&[]), &[])
            .unwrap()
            .0
            .is_none());
        assert!(set(tools(), Some(json!("required")))
            .select(Some(&[]), &[])
            .is_err());
        let named = json!({"type": "function", "function": {"name": "bash"}});
        assert!(set(tools(), Some(named))
            .select(Some(&allow(&["read"])), &[])
            .is_err());
        // No allowlist: everything, untouched.
        let (all, report) = set(tools(), None).select(None, &[]).unwrap();
        assert_eq!(all.unwrap().len(), 2);
        assert!(!report.reduced());
    }

    #[test]
    fn an_oversized_catalog_drops_whole_tools_and_keeps_the_needed_ones() {
        let big = |name: &str| {
            let values: Vec<String> = (0..600).map(|n| format!("{name}_value_{n}")).collect();
            tool(
                name,
                json!({"type": "object", "properties": {"v": {"enum": values}}}),
            )
        };
        let tools: Vec<Value> = ["a", "b", "c", "d", "e", "f", "g", "h"]
            .iter()
            .map(|name| big(name))
            .collect();
        let named = json!({"type": "function", "function": {"name": "h"}});
        let history = [crate::memory::ChatMessage {
            role: "assistant".to_owned(),
            content: render_assistant_turn(
                "",
                &[ToolCall {
                    id: "c1".to_owned(),
                    name: "g".to_owned(),
                    arguments: json!({}),
                    ordinal: 0,
                }],
            ),
        }];
        let select = || {
            set(tools.clone(), Some(named.clone()))
                .select(None, &history)
                .unwrap()
        };
        let (selected, report) = select();
        let selected = selected.unwrap();
        let protocol = selected.protocol();
        assert!(crate::context::estimate_message_tokens(&protocol) <= CATALOG_TOKEN_LIMIT);
        assert!(report.over_budget > 0);
        assert_eq!(selected.len() + report.over_budget, 8);
        for name in ["a", "g", "h"] {
            assert!(protocol.contains(&format!("{name}_value_599")), "{name}");
        }
        assert!(!protocol.contains("f_value_0"));
        assert_eq!(select().0.unwrap().protocol(), protocol, "deterministic");
    }
}
