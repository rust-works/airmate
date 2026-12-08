//! Replays the requests a real `claude -p` session sent, against a scripted upstream.
//!
//! The policy tables are built from published API definitions, and a real client sends more than
//! those list. `tests/fixtures/claude_code_session.json` keeps what one actually sent (see its
//! `_note`).

mod support;

use serde_json::{json, Value};
use support::{env_with_key, yaml_for, Mock, Part, Reply, Resp, TestGateway};

const SESSION: &str = include_str!("fixtures/claude_code_session.json");

/// The upstream's answer to every request: some reasoning, some text and a `Bash` call.
const UPSTREAM_REPLY: &str = concat!(
    r#"data: {"id":"c1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"I will run the command."},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","choices":[{"index":0,"delta":{"content":"Running it."},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_gw1","type":"function","function":{"name":"Bash","arguments":"{\"command\":\"echo gateway-ok\"}"}}]},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":20,"completion_tokens":14}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

async fn start() -> (Mock, TestGateway) {
    let mock = Mock::start(|_| Reply::sse(vec![Part::Bytes(UPSTREAM_REPLY.into())])).await;
    let env = env_with_key("UP_KEY", "sk-upstream-secret");
    let yaml = yaml_for(&mock.url(), "chat", "fireworks", "", "");
    let gw = TestGateway::start_with_env(&yaml, &env).await;
    (mock, gw)
}

async fn send(gw: &TestGateway, body: &Value) -> Resp {
    gw.post_with(
        "/v1/messages?beta=true",
        body,
        &[("anthropic-version", "2023-06-01")],
    )
    .await
}

fn ignored(r: &Resp) -> Vec<&str> {
    r.header("x-airmate-ignored")
        .map(|v| v.split(',').map(str::trim).collect())
        .unwrap_or_default()
}

/// The JSON of every event in an SSE reply.
fn events(r: &Resp) -> Vec<Value> {
    r.text()
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

fn assistant_message(upstream_request: &Value) -> &Value {
    upstream_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap()
}

#[tokio::test]
async fn a_recorded_claude_code_session_replays() {
    let session: Value = serde_json::from_str(SESSION).unwrap();
    let (mock, gw) = start().await;

    // Turn 1 as sent: `safeguards` is a safety control that is never dropped silently, so the
    // request is refused (Claude Code retries without it).
    let turn1 = session["turn1"].clone();
    let refused = send(&gw, &turn1).await;
    assert_eq!(refused.status, 400, "{}", refused.text());
    let message = refused.json()["error"]["message"].to_string();
    assert!(message.contains("safeguards"), "{message}");
    assert_eq!(mock.count(), 0, "a refused request never reaches upstream");

    // Turn 1 as Claude Code retries it: accepted, `display: updates` included.
    let mut retried = turn1;
    retried.as_object_mut().unwrap().remove("safeguards");
    assert_eq!(retried["thinking"]["display"], "updates");
    let first = send(&gw, &retried).await;
    assert_eq!(first.status, 200, "{}", first.text());
    for field in ["context_management", "metadata"] {
        assert!(ignored(&first).contains(&field), "{:?}", ignored(&first));
    }
    let reply = events(&first);
    assert_eq!(reply.last().unwrap()["type"], "message_stop");
    let signature = reply
        .iter()
        .find(|e| e["delta"]["type"] == "signature_delta")
        .expect("the thinking block is signed")["delta"]["signature"]
        .clone();

    // Turn 2, with the signature this gateway issued on turn 1.
    let mut turn2 = session["turn2"].clone();
    assert_eq!(turn2["messages"][2]["content"][0]["type"], "thinking");
    turn2["messages"][2]["content"][0]["signature"] = signature;
    let second = send(&gw, &turn2).await;
    assert_eq!(second.status, 200, "{}", second.text());
    assert!(
        !ignored(&second).contains(&"thinking_unverified"),
        "{:?}",
        ignored(&second)
    );

    let seen = mock.recorded();
    assert_eq!(seen.len(), 2);
    let sent = seen[1].json();
    assert_eq!(sent["reasoning_effort"], "medium");
    assert!(sent.get("thinking").is_none());
    assert_eq!(sent["tools"].as_array().unwrap().len(), 21);
    let assistant = assistant_message(&sent);
    assert_eq!(assistant["reasoning_content"], "I will run the command.");
    assert_eq!(assistant["tool_calls"][0]["function"]["name"], "Bash");
    let roles: Vec<&str> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "system", "assistant", "tool", "system"]
    );
}

#[tokio::test]
async fn a_conversation_signed_by_another_gateway_continues_without_its_reasoning() {
    // A client moved to airmate mid-conversation sends back a signature airmate did not make.
    let session: Value = serde_json::from_str(SESSION).unwrap();
    let (mock, gw) = start().await;
    let r = send(&gw, &session["turn2"]).await;
    assert_eq!(r.status, 200, "{}", r.text());
    assert!(
        ignored(&r).contains(&"thinking_unverified"),
        "{:?}",
        ignored(&r)
    );
    let sent = mock.recorded()[0].json();
    let assistant = assistant_message(&sent);
    assert!(assistant.get("reasoning_content").is_none(), "{assistant}");
    assert_eq!(assistant["tool_calls"][0]["function"]["name"], "Bash");
    assert_eq!(json!("call_gw1"), assistant["tool_calls"][0]["id"]);
}
