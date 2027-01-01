//! Requests shaped like Hermes Agent's, replayed through the real chat route
//! with a scripted provider. Shapes and sizes follow Hermes Agent's public
//! source (its `custom` provider profile); every text here is synthetic.
use super::real_chat_router_scripted_backend_tests::fixture_with_server_config;
use super::*;
use crate::chat_backend::{test_support::ScriptedSend, ChatEvent};
use axum::body::to_bytes;
use tower::ServiceExt;

/// A tool as Hermes declares it: name, description characters, parameters
/// as (name, required), all strings.
fn tool(name: &str, description: &str, params: &[(&str, bool)]) -> serde_json::Value {
    let properties: serde_json::Map<String, serde_json::Value> = params
        .iter()
        .map(|(param, _)| {
            (
                (*param).to_owned(),
                serde_json::json!({"type": "string", "description": format!("The {param} value for {name}, as plain text.")}),
            )
        })
        .collect();
    let required: Vec<&str> = params
        .iter()
        .filter(|(_, required)| *required)
        .map(|(param, _)| *param)
        .collect();
    serde_json::json!({"type": "function", "function": {
        "name": name,
        "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required}
    }})
}

const LISTING: &str = "Search 3 additional tools that are loaded on demand. Send one keyword query per capability you need; returns matching tool names and descriptions. Then `tool_describe` loads schemas and `tool_call` invokes.\n\nEvery tool listed below exists: go straight to `tool_describe` when you see the exact name.\n\nDeferred tool catalog (call schemas via `tool_describe`, invoke via `tool_call`):\n- todo_list: Keep the task list.\nacme tools (2):\n- mcp__acme__create_ticket: Create a ticket.\n- mcp__acme__find_ticket: Find a ticket.";

/// Hermes' default eager tools, in the order it sends them: by name.
fn hermes_tools() -> serde_json::Value {
    if let Ok(path) = std::env::var("HERMES_TOOLS_JSON") {
        // Local measurement only: a catalog read from a Hermes checkout.
        return serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    }
    let long = "Does this one thing for the user and returns the result as text. ".repeat(8);
    serde_json::json!([
        tool("clarify", &long, &[("question", true), ("choices", false)]),
        tool(
            "delegate_task",
            &long,
            &[("tasks", true), ("action", false)]
        ),
        tool("execute_code", &long, &[("code", true), ("reset", false)]),
        tool(
            "memory",
            &long,
            &[("action", true), ("content", false), ("target", true)]
        ),
        tool(
            "patch",
            &long,
            &[
                ("path", false),
                ("old_string", false),
                ("new_string", false),
                ("mode", false)
            ]
        ),
        tool(
            "read_file",
            &long,
            &[("path", true), ("offset", false), ("limit", false)]
        ),
        tool(
            "search_files",
            &long,
            &[("pattern", true), ("path", false), ("target", false)]
        ),
        tool("skill_manage", &long, &[("operations", true)]),
        tool("skill_view", &long, &[("name", true), ("file_path", false)]),
        tool("skills_list", &long, &[("category", false)]),
        tool(
            "terminal",
            &long,
            &[
                ("command", true),
                ("timeout", false),
                ("workdir", false),
                ("background", false)
            ]
        ),
        tool("tool_call", &long, &[("calls", true)]),
        tool("tool_describe", &long, &[("names", true)]),
        tool(
            "tool_search",
            LISTING,
            &[("queries", true), ("limit", false)]
        ),
        tool("web_extract", &long, &[("urls", true)]),
        tool("web_search", &long, &[("query", true), ("limit", false)]),
        tool("write_file", &long, &[("path", true), ("content", true)]),
    ])
}

const IDENTITY: &str = "SENTINEL_IDENTITY you are the user's agent.";
const RUNTIME: &str = "SENTINEL_RUNTIME Current working directory: /home/u/project";

/// Hermes' system prompt: identity first, project rules and skills in the
/// middle, memory and the working directory last.
fn system_prompt(chars: usize) -> String {
    let filler = "- skill-name: Use when the task needs it. It explains the steps.\n";
    let body = filler.repeat(chars.saturating_sub(IDENTITY.len() + RUNTIME.len()) / filler.len());
    format!("{IDENTITY}\n{body}{RUNTIME}")
}

fn read_step(index: usize, chars: usize) -> [serde_json::Value; 2] {
    let id = format!("call_{index}");
    let line = format!("{index:04}|let value_{index} = compute({index}); // source line\n");
    [
        serde_json::json!({"role": "assistant", "content": "", "tool_calls": [{
            "id": id, "type": "function",
            "function": {"name": "read_file", "arguments": format!("{{\"path\":\"src/f{index}.rs\"}}")}
        }]}),
        serde_json::json!({"role": "tool", "tool_call_id": id,
            "content": format!("SENTINEL_RESULT_{index} {}", line.repeat(chars / line.len()))}),
    ]
}

/// The body of a Hermes main-loop request.
fn hermes_body(
    model: &str,
    system_chars: usize,
    steps: usize,
    result_chars: usize,
) -> serde_json::Value {
    let mut messages = vec![
        serde_json::json!({"role": "system", "content": system_prompt(system_chars)}),
        serde_json::json!({"role": "user", "content": "SENTINEL_TASK fix the failing test"}),
    ];
    for index in 0..steps {
        messages.extend(read_step(index, result_chars));
    }
    serde_json::json!({
        "model": model,
        "messages": messages,
        "tools": hermes_tools(),
        "reasoning_effort": "medium",
        "stream": true,
        "stream_options": {"include_usage": true}
    })
}

fn answer(content: &str) -> ScriptedSend {
    ScriptedSend::Events(vec![
        Ok(ChatEvent {
            content: content.to_owned(),
            done: false,
            provider_tool_calls: 0,
        }),
        Ok(ChatEvent {
            content: String::new(),
            done: true,
            provider_tool_calls: 0,
        }),
    ])
}

const CALL: &str =
    "```tool_call\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.rs\"}}\n```";

struct Replay {
    status: StatusCode,
    body: String,
    /// (provider, prompt) of every provider send.
    sends: Vec<(String, String)>,
    elapsed_ms: f64,
}

async fn replay(providers: &[&str], body: &serde_json::Value) -> Replay {
    let memory = Arc::new(UnifiedMemory::new(8_000));
    let (app, _, backend) = fixture_with_server_config(
        providers,
        vec![answer(CALL), answer(CALL), answer(CALL)],
        None,
        memory.clone(),
        memory,
        config::ServerConfig {
            availability_wait_seconds: 0,
            ..config::ServerConfig::default()
        },
    );
    let started = std::time::Instant::now();
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    Replay {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        sends: backend
            .observed_requests()
            .await
            .into_iter()
            .map(|request| (request.provider.as_str().to_owned(), request.prompt))
            .collect(),
    }
}

/// Prints what Hermes-shaped requests go through. Run with
/// `cargo test --bin chat-gateway-rs hermes_request_profile -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "measurement, not a check"]
async fn hermes_request_profile() {
    println!("scenario | status | provider | prompt bytes | catalog bytes | identity | cwd | task | results kept | tools offered | deferred names | gateway ms");
    let plain = |mut body: serde_json::Value| {
        body.as_object_mut().unwrap().remove("reasoning_effort");
        body
    };
    let mut cases = vec![(
        "as sent, first turn 14k".to_owned(),
        vec!["chatgpt"],
        hermes_body("chatgpt/fake-model", 14_000, 0, 0),
    )];
    for system in [14_000, 18_000, 24_000, 38_000] {
        cases.push((
            format!("first turn, system {system}"),
            vec!["chatgpt"],
            plain(hermes_body("chatgpt/fake-model", system, 0, 0)),
        ));
    }
    for system in [14_000, 24_000] {
        for steps in [1, 3, 6, 12] {
            cases.push((
                format!("step {steps}, system {system}, 8k results"),
                vec!["chatgpt"],
                plain(hermes_body("chatgpt/fake-model", system, steps, 8_000)),
            ));
        }
    }
    for steps in [0, 1, 2, 3, 6] {
        cases.push((
            format!("auto, step {steps}, system 14000"),
            vec!["chatgpt", "metaai"],
            plain(hermes_body("auto", 14_000, steps, 8_000)),
        ));
    }
    for steps in [0, 3] {
        cases.push((
            format!("gemini, step {steps}"),
            vec!["gemini"],
            plain(hermes_body("gemini/fake-model", 14_000, steps, 8_000)),
        ));
    }
    let mut big = plain(hermes_body("chatgpt/fake-model", 14_000, 0, 0));
    let tools = big["tools"].as_array_mut().unwrap();
    for index in 0..60 {
        tools.push(tool(
            &format!("mcp__acme__action_{index:02}"),
            &"Changes one record in the external system and returns it. ".repeat(6),
            &[
                ("id", true),
                ("title", false),
                ("body", false),
                ("labels", false),
                ("state", false),
            ],
        ));
    }
    tools.sort_by_key(|tool| tool["function"]["name"].as_str().unwrap().to_owned());
    cases.push(("60 more tools, no bridge".to_owned(), vec!["chatgpt"], big));
    for (name, providers, body) in cases {
        let replay = replay(&providers, &body).await;
        let (provider, prompt) = replay.sends.first().cloned().unwrap_or_default();
        let catalog = prompt
            .find("TOOLS_BEGIN")
            .zip(prompt.find("TOOLS_END"))
            .map_or("", |(a, b)| &prompt[a..b]);
        let results = (0..12)
            .filter(|index| prompt.contains(&format!("SENTINEL_RESULT_{index} ")))
            .count();
        let missing: Vec<String> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .filter(|name| !catalog.contains(&format!("\n- {name}(")) && !name.starts_with("mcp__"))
            .collect();
        let yes = |found: bool| if found { "yes" } else { "NO" };
        println!(
            "{name} | {} | {provider} | {} | {} | {} | {} | {} | {results} | missing {missing:?} | {} | {:.1}",
            replay.status.as_u16(), prompt.len(), catalog.len(),
            yes(prompt.contains("SENTINEL_IDENTITY")), yes(prompt.contains("SENTINEL_RUNTIME")),
            yes(prompt.contains("SENTINEL_TASK")), yes(catalog.contains("mcp__acme__find_ticket")), replay.elapsed_ms,
        );
        if !replay.status.is_success() {
            println!("    {}", replay.body);
        }
    }
}

#[tokio::test]
async fn hermes_main_request_is_accepted_as_sent() {
    let body = hermes_body("chatgpt/fake-model", 14_000, 0, 0);
    let first = replay(&["chatgpt"], &body).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert!(first.body.contains("\"tool_calls\""));
    // Reported, so the client can see that it had no effect.
    assert!(first
        .body
        .contains("\"x_gateway_ignored_parameters\":[\"reasoning_effort\"]"));

    for (field, value) in [
        ("reasoning_effort", serde_json::json!(3)),
        ("temperature", serde_json::json!(0.3)),
        (
            "response_format",
            serde_json::json!({"type": "json_object"}),
        ),
    ] {
        let mut body = body.clone();
        body[field] = value;
        let refused = replay(&["chatgpt"], &body).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{field}");
        assert!(refused.sends.is_empty());
    }
}

#[tokio::test]
async fn an_agent_turn_keeps_the_clients_system_prompt() {
    for (system_chars, steps) in [(24_000, 0), (38_000, 0), (14_000, 12), (24_000, 12)] {
        let body = hermes_body("chatgpt/fake-model", system_chars, steps, 8_000);
        let turn = replay(&["chatgpt"], &body).await;
        let prompt = &turn.sends[0].1;
        let case = format!("system {system_chars}, {steps} steps");
        assert_eq!(prompt.matches("SENTINEL_IDENTITY").count(), 1, "{case}");
        assert_eq!(prompt.matches("SENTINEL_RUNTIME").count(), 1, "{case}");
        assert_eq!(prompt.matches("SENTINEL_TASK").count(), 1, "{case}");
        // Its room comes out of the older steps, never the newest result.
        assert!(prompt.len() < 100_000, "{case}: {} bytes", prompt.len());
        if steps > 0 {
            assert!(prompt.contains(&format!("SENTINEL_RESULT_{} ", steps - 1)));
            assert!(!prompt.contains("SENTINEL_RESULT_0 "));
            let (system, task) = (
                prompt.find("SENTINEL_IDENTITY"),
                prompt.find("SENTINEL_TASK"),
            );
            assert!(system < task && task < prompt.find("SENTINEL_RESULT_"));
        }
    }
}

#[tokio::test]
async fn on_demand_tools_reach_the_provider_by_name() {
    let turn = replay(
        &["chatgpt"],
        &hermes_body("chatgpt/fake-model", 14_000, 0, 0),
    )
    .await;
    let prompt = &turn.sends[0].1;
    for name in [
        "todo_list",
        "mcp__acme__create_ticket",
        "mcp__acme__find_ticket",
    ] {
        assert!(prompt.contains(&format!("\n    - {name}: ")), "{name}");
        // Not an entry of the gateway's own catalog: it cannot be called.
        assert!(!prompt.contains(&format!("\n- {name}")), "{name}");
    }
}

#[tokio::test]
async fn prompt_size_routing_counts_the_tool_catalog() {
    let first = replay(&["chatgpt", "metaai"], &hermes_body("auto", 14_000, 0, 0)).await;
    assert_eq!(first.sends[0].0, "chatgpt");
    assert!(first.sends[0].1.len() <= 32_000);

    // The conversation alone is under 32,000 bytes; with the catalog the
    // prompt is over it (#2324).
    let second = replay(
        &["chatgpt", "metaai"],
        &hermes_body("auto", 14_000, 1, 10_000),
    )
    .await;
    let (provider, prompt) = &second.sends[0];
    let catalog = prompt.find("TOOLS_END").unwrap();
    assert!(prompt.len() - catalog < 32_000 && prompt.len() > 32_000);
    assert_eq!(provider, "metaai");
}

#[tokio::test]
async fn a_small_input_limit_keeps_the_working_tools() {
    let turn = replay(&["gemini"], &hermes_body("gemini/fake-model", 14_000, 0, 0)).await;
    let prompt = &turn.sends[0].1;
    for name in [
        "patch",
        "read_file",
        "search_files",
        "terminal",
        "write_file",
    ] {
        assert!(prompt.contains(&format!("\n- {name}(")), "{name}");
    }
}
