//! Comprehensive wiremock + SQLite regression tests for `PowerMcpAssistantClient`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use dtek_storage::AssistantConversationContextStore;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::models::{AssistantAddressCandidate, AssistantGroupCandidate, OpenAiAssistantOptions};

struct TestClock(Mutex<DateTime<Utc>>);

impl TestClock {
    fn new(dt: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(dt)))
    }

    fn set(&self, dt: DateTime<Utc>) {
        *self.0.lock() = dt;
    }
}

impl AssistantClock for TestClock {
    fn utc_now(&self) -> DateTime<Utc> {
        *self.0.lock()
    }
}

type ToolHandler = Arc<dyn Fn(&str, &Value, usize) -> Value + Send + Sync>;
type OpenAiHandler = Arc<dyn Fn(&Value, usize) -> Value + Send + Sync>;

struct MockMcpResponder {
    access: Value,
    tools: Vec<Value>,
    sse: bool,
    on_call: ToolHandler,
    tool_calls: Arc<Mutex<Vec<(String, Value)>>>,
    headers_seen: Arc<Mutex<Vec<HashMap<String, String>>>>,
    call_count: AtomicUsize,
}

impl MockMcpResponder {
    fn new(access: Value, tools: Vec<Value>, on_call: ToolHandler) -> Self {
        Self {
            access,
            tools,
            sse: false,
            on_call,
            tool_calls: Arc::new(Mutex::new(Vec::new())),
            headers_seen: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
        }
    }

    fn with_sse(mut self) -> Self {
        self.sse = true;
        self
    }

    fn respond_json(&self, id: Value, result: Value) -> ResponseTemplate {
        let envelope = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        });
        if self.sse {
            let body = format!("event: message\ndata: {}\n\n", envelope);
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "sess-test-1")
                .set_body_raw(body.into_bytes(), "text/event-stream")
        } else {
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "sess-test-1")
                .set_body_json(envelope)
        }
    }
}

impl Respond for MockMcpResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut hdrs = HashMap::new();
        for (k, v) in &request.headers {
            if let Ok(s) = v.to_str() {
                hdrs.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
            }
        }
        self.headers_seen.lock().push(hdrs);

        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(v) => v,
            Err(_) => return ResponseTemplate::new(400),
        };
        let method_name = body["method"].as_str().unwrap_or("");
        let id = body.get("id").cloned().unwrap_or(Value::Null);

        match method_name {
            "initialize" => self.respond_json(
                id,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "serverInfo": { "name": "mock-power-mcp", "version": "1.0" }
                }),
            ),
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/list" => self.respond_json(id, json!({ "tools": self.tools })),
            "tools/call" => {
                let name = body["params"]["name"].as_str().unwrap_or("");
                let args = body["params"]["arguments"].clone();
                if name == "get_access" {
                    return self.respond_json(
                        id,
                        json!({
                            "structuredContent": self.access
                        }),
                    );
                }
                let seq = self.call_count.fetch_add(1, Ordering::SeqCst);
                self.tool_calls.lock().push((name.to_owned(), args.clone()));
                let res = (self.on_call)(name, &args, seq);
                self.respond_json(id, res)
            }
            _ => ResponseTemplate::new(404),
        }
    }
}

struct MockOpenAiResponder {
    on_req: OpenAiHandler,
    requests: Arc<Mutex<Vec<Value>>>,
    call_count: AtomicUsize,
}

impl MockOpenAiResponder {
    fn new(on_req: OpenAiHandler) -> Self {
        Self {
            on_req,
            requests: Arc::new(Mutex::new(Vec::new())),
            call_count: AtomicUsize::new(0),
        }
    }
}

impl Respond for MockOpenAiResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let seq = self.call_count.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().push(body.clone());
        let resp = (self.on_req)(&body, seq);
        ResponseTemplate::new(200).set_body_json(resp)
    }
}

fn tool_def(name: &str) -> Value {
    json!({
        "name": name,
        "description": format!("Mock {name}"),
        "inputSchema": {
            "type": "object",
            "properties": {}
        }
    })
}

fn all_mcp_tools_with_unknown() -> Vec<Value> {
    let mut v: Vec<Value> = [
        "get_access",
        "list_sources",
        "get_schedule",
        "my_addresses",
        "address_state",
        "address_history",
        "search_addresses",
        "address_preview",
        "resolve_location",
        "get_operator_contacts",
        "list_databases",
        "list_tables",
        "describe_table",
        "read_rows",
        "query",
        "service_overview",
        "source_building_stats",
        "delete_everything",
    ]
    .iter()
    .map(|n| tool_def(n))
    .collect();
    v.shrink_to_fit();
    v
}

fn openai_tool_call(call_id: &str, name: &str, args: Value) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args.to_string()
                    }
                }]
            }
        }]
    })
}

fn openai_text(text: &str) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": text
            }
        }]
    })
}

fn test_options(openai_server: &MockServer, mcp_server: &MockServer) -> OpenAiAssistantOptions {
    OpenAiAssistantOptions {
        open_ai_enabled: true,
        open_ai_api_key: "sk-test-openai-key".to_owned(),
        open_ai_model: "gpt-5.2".to_owned(),
        open_ai_chat_completions_url: format!("{}/v1/chat/completions", openai_server.uri()),
        open_ai_assistant_enabled: true,
        power_mcp_url: format!("{}/mcp", mcp_server.uri()),
        power_mcp_token: "power-mcp-test-secret".to_owned(),
        open_ai_timeout_seconds: 15,
        power_mcp_timeout_seconds: 10,
        power_mcp_statistics_timeout_seconds: 10,
        ..Default::default()
    }
}

fn schedule_hours_with_outage(outage_hours: &[u32]) -> Value {
    let mut hours = serde_json::Map::new();
    for h in 1..=24u32 {
        let state = if outage_hours.contains(&h) {
            "no"
        } else {
            "yes"
        };
        hours.insert(h.to_string(), Value::String(state.to_owned()));
    }
    Value::Object(hours)
}

fn sample_group_schedule_result(
    source_id: &str,
    group: &str,
    date: &str,
    outage_hours: &[u32],
) -> Value {
    json!({
        "structuredContent": {
            "source_id": source_id,
            "source_label": "ДТЕК Київські регіональні електромережі",
            "selected_group": group,
            "selected_group_label": format!("Черга {}", group.trim_start_matches("GPV")),
            "available_groups": [group, "GPV5.2"],
            "days": [{
                "date": date,
                "groups": {
                    group: {
                        "name": format!("Черга {}", group.trim_start_matches("GPV")),
                        "hours": schedule_hours_with_outage(outage_hours)
                    }
                }
            }]
        }
    })
}

fn sample_address_preview_result(
    source_id: &str,
    settlement: &str,
    street: &str,
    building: &str,
    group: &str,
    date: &str,
    outage_hours: &[u32],
) -> Value {
    json!({
        "structuredContent": {
            "source_id": source_id,
            "source_label": "ДТЕК Київські регіональні електромережі",
            "settlement": settlement,
            "street": street,
            "building": building,
            "state": {
                "freshness": "fresh",
                "schedule_applicable": true,
                "lines": [{
                    "label": "Основна лінія",
                    "group": group,
                    "group_name": format!("Черга {}", group.trim_start_matches("GPV")),
                    "schedule": {
                        "days": [{
                            "date": date,
                            "hours": schedule_hours_with_outage(outage_hours)
                        }]
                    }
                }]
            }
        }
    })
}

#[tokio::test]
async fn production_client_rejects_http_and_credentialed_urls_before_network() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    Mock::given(method("POST"))
        .respond_with(move |_: &Request| {
            hits_c.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200)
        })
        .mount(&mcp_server)
        .await;

    let http = build_direct_http_client().unwrap();
    let client = PowerMcpAssistantClient::with_clients(
        http.clone(),
        http,
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    );

    // 1. Insecure http:// MCP endpoint rejected before hitting wiremock!
    let mut opts = test_options(&openai_server, &mcp_server);
    opts.open_ai_chat_completions_url = "https://api.openai.com/v1/chat/completions".to_owned();
    let reply = client
        .reply(&opts, 123, false, "Який графік?", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply, UNAVAILABLE_REPLY);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Credentialed https://user:pass@... MCP endpoint rejected!
    opts.power_mcp_url = "https://user:pass@power-api-mcp.example.invalid/mcp".to_owned();
    let reply2 = client
        .reply(&opts, 123, false, "Який графік?", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply2, UNAVAILABLE_REPLY);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn signed_principal_headers_and_fail_closed_access_before_llm() {
    let cases = [
        (
            "wrong_user",
            json!({ "telegram_id": 999, "read_only": true, "role": "user" }),
        ),
        (
            "wrong_role",
            json!({ "telegram_id": 123, "read_only": true, "role": "admin" }),
        ),
        (
            "not_read_only",
            json!({ "telegram_id": 123, "read_only": false, "role": "user" }),
        ),
        ("missing_fields", json!({ "allowed": false })),
    ];

    for (label, access_payload) in cases {
        let openai_server = MockServer::start().await;
        let mcp_server = MockServer::start().await;
        let openai_hits = Arc::new(AtomicUsize::new(0));
        let openai_hits_c = Arc::clone(&openai_hits);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |_: &Request| {
                openai_hits_c.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(openai_text("should never run"))
            })
            .mount(&openai_server)
            .await;

        let mcp = MockMcpResponder::new(
            access_payload,
            all_mcp_tools_with_unknown(),
            Arc::new(|_, _, _| json!({})),
        );
        let headers_seen = Arc::clone(&mcp.headers_seen);
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(mcp)
            .mount(&mcp_server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&mcp_server)
            .await;

        let client = PowerMcpAssistantClient::for_wiremock_tests(
            TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
            Arc::new(NoopAssistantContextStore),
        )
        .unwrap();
        let opts = test_options(&openai_server, &mcp_server);
        let reply = client
            .reply(&opts, 123, false, "Який графік?", CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(reply, ACCESS_DENIED_REPLY, "case={label}");
        assert_eq!(
            openai_hits.load(Ordering::SeqCst),
            0,
            "OpenAI must NEVER be called when get_access fails ({label})"
        );
        let hdrs = headers_seen.lock();
        assert!(!hdrs.is_empty());
        assert_eq!(
            hdrs[0].get("authorization").map(String::as_str),
            Some("Bearer power-mcp-test-secret")
        );
        assert!(hdrs[0].contains_key("x-power-context"));
        assert!(hdrs[0].contains_key("x-power-signature"));
        assert_eq!(
            hdrs[0].get("mcp-protocol-version").map(String::as_str),
            Some("2025-03-26")
        );
    }
}

#[tokio::test]
async fn role_scoped_tool_discovery_blocks_admin_and_unknown_tools_for_ordinary_users() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|_, _, _| json!({ "structuredContent": { "ok": true, "data": {} } })),
    );
    let mcp_calls = Arc::clone(&mcp.tool_calls);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    // Model attempts to call forbidden admin tool `query` on round 0, then answers on round 1.
    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call("call_1", "query", json!({ "sql": "SELECT 1" })),
        _ => openai_text("Немає доступу до цього інструменту."),
    }));
    let oa_reqs = Arc::clone(&oa.requests);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply(
            &opts,
            123,
            false,
            "Покажи таблиці бази",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // Fail-closed: calling a disallowed/unlisted tool aborts safely without dispatching it to MCP!
    assert_eq!(reply, UNAVAILABLE_REPLY);

    // Verify tool list sent to OpenAI contained ONLY the 10 personal tools (no admin / unknown tools).
    let reqs = oa_reqs.lock();
    let sent_tool_names: Vec<&str> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(sent_tool_names.len(), 10);
    assert!(!sent_tool_names.contains(&"query"));
    assert!(!sent_tool_names.contains(&"source_building_stats"));
    assert!(!sent_tool_names.contains(&"delete_everything"));

    // Verify `query` was NEVER dispatched to MCP!
    let dispatched = mcp_calls.lock();
    assert!(dispatched.is_empty());
}

#[tokio::test]
async fn admin_user_discovers_admin_tools_and_filters_unknown_tools() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 777, "read_only": true, "role": "admin" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, _, _| {
            if name == "service_overview" {
                json!({ "structuredContent": { "ok": true, "data": { "subscriptions": 42 } } })
            } else {
                json!({ "structuredContent": { "ok": true, "data": {} } })
            }
        }),
    );
    let mcp_calls = Arc::clone(&mcp.tool_calls);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call("call_adm", "service_overview", json!({})),
        _ => openai_text("Усього активних підписок: 42."),
    }));
    let oa_reqs = Arc::clone(&oa.requests);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply(
            &opts,
            777,
            true,
            "Покажи огляд сервісу",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(reply.contains("42"));

    let reqs = oa_reqs.lock();
    let sent_tool_names: Vec<&str> = reqs[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert_eq!(sent_tool_names.len(), 17);
    assert!(sent_tool_names.contains(&"service_overview"));
    assert!(sent_tool_names.contains(&"query"));
    assert!(!sent_tool_names.contains(&"delete_everything"));
    assert_eq!(mcp_calls.lock().len(), 1);
    assert_eq!(mcp_calls.lock()[0].0, "service_overview");
}

#[tokio::test]
async fn sse_transport_truncates_large_tool_outputs_and_enforces_round_budget() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let big_text = "А".repeat(25_000);
    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(move |_, _, _| {
            json!({
                "structuredContent": {
                    "ok": true,
                    "data": { "note": big_text }
                }
            })
        }),
    )
    .with_sse();
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    // With max_tool_rounds = 2: round 0 calls tool, round 1 calls tool, final round 2 has tool_choice="none"!
    let oa = MockOpenAiResponder::new(Arc::new(|req, seq| {
        if seq < 2 {
            openai_tool_call(&format!("c_{seq}"), "list_sources", json!({}))
        } else {
            assert_eq!(req["tool_choice"], "none");
            openai_text("Підсумок за джерелами.")
        }
    }));
    let oa_reqs = Arc::clone(&oa.requests);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let mut opts = test_options(&openai_server, &mcp_server);
    opts.open_ai_assistant_max_tool_rounds = 2;
    let reply = client
        .reply(
            &opts,
            123,
            false,
            "Які є джерела?",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(reply, "Підсумок за джерелами.");

    // Verify tool output sent back to OpenAI on round 1 was truncated with `truncated: true`.
    let reqs = oa_reqs.lock();
    let tool_msg = reqs[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "c_0")
        .unwrap();
    let content_str = tool_msg["content"].as_str().unwrap();
    assert!(content_str.chars().count() <= 21_000);
    let parsed: Value = serde_json::from_str(content_str).unwrap();
    assert_eq!(parsed["truncated"], Value::Bool(true));
}

#[tokio::test]
async fn ambiguous_search_emits_address_choices_and_group_comparison_emits_no_single_group() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    let now = Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap();

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, args, _| match name {
            "search_addresses" => json!({
                "structuredContent": {
                    "ambiguous": true,
                    "has_more": true,
                    "matches": [
                        {
                            "match_kind": "suggestion",
                            "source_id": "dtek-kyiv-oblast",
                            "source_label": "Київська область",
                            "settlement": "м. Бровари",
                            "street": "вул. Київська",
                            "building": "10",
                            "address_label": "м. Бровари, вул. Київська, 10"
                        },
                        {
                            "match_kind": "suggestion",
                            "source_id": "dtek-kyiv-oblast",
                            "source_label": "Київська область",
                            "settlement": "м. Бровари",
                            "street": "вул. Київська",
                            "building": "10А",
                            "address_label": "м. Бровари, вул. Київська, 10А"
                        }
                    ]
                }
            }),
            "get_schedule" => {
                let g = args["group"].as_str().unwrap_or("4.1");
                let canonical = if g.starts_with("GPV") {
                    g.to_owned()
                } else {
                    format!("GPV{g}")
                };
                sample_group_schedule_result(
                    "dtek-kyiv-oblast",
                    &canonical,
                    "2026-04-20",
                    &[10, 11],
                )
            }
            _ => json!({ "structuredContent": {} }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call(
            "c_g1",
            "get_schedule",
            json!({ "source_id": "dtek-kyiv-oblast", "group": "4.1" }),
        ),
        1 => openai_tool_call(
            "c_g2",
            "get_schedule",
            json!({ "source_id": "dtek-kyiv-oblast", "group": "5.2" }),
        ),
        _ => openai_text("Порівняння черг 4.1 та 5.2 на сьогодні."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(now),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);

    // 1. Ambiguous suggestion list -> emits `choices` and NO single `address`.
    let r_choices = client
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(123, false, "Бровари Київська 10", CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(r_choices.address.is_none());
    let choices = r_choices
        .choices
        .expect("expected address suggestion choices");
    assert_eq!(choices.options.len(), 2);
    assert_eq!(choices.options[0].address.as_ref().unwrap().building, "10");
    assert_eq!(choices.options[1].address.as_ref().unwrap().building, "10А");
    assert!(openai_server.received_requests().await.unwrap().is_empty());

    // 2. Comparing two groups (4.1 vs 5.2) NEVER emits a single group action button!
    let r_cmp = client
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(
                123,
                false,
                "Порівняй чергу 4.1 і чергу 5.2 у Київській області",
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    assert!(
        r_cmp.group.is_none(),
        "group comparison must not emit a single group button: {:?}",
        r_cmp.group
    );
}

#[tokio::test]
async fn oversized_mcp_response_fails_closed_without_oom() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let huge = "Z".repeat(MAX_RESPONSE_BYTES + 1024);
    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(move |_, _, _| json!({ "structuredContent": { "blob": huge } })),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_, _| {
        openai_tool_call("c_big", "list_sources", json!({}))
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply(&opts, 123, false, "Які джерела?", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(reply, UNAVAILABLE_REPLY);
}

#[tokio::test]
async fn current_power_status_wiremock_overrides_hallucinated_model_text() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    // 2026-04-20 07:30 UTC = 2026-04-20 10:30 Kyiv (UTC+3), inside hour 11 (10:00-11:00) outage!
    let now = Utc.with_ymd_and_hms(2026, 4, 20, 7, 30, 0).unwrap();

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, _args, _| match name {
            "get_schedule" => {
                sample_group_schedule_result("dtek-kyiv-oblast", "GPV4.1", "2026-04-20", &[11, 12])
            }
            _ => json!({ "structuredContent": {} }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call(
            "c_now",
            "get_schedule",
            json!({ "source_id": "dtek-kyiv-oblast", "group": "4.1" }),
        ),
        _ => openai_text("Зараз світло точно є!"),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(now),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply(
            &opts,
            123,
            false,
            "Чи є зараз світло Київська область черга 4.1?",
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Must override hallucinated "світло точно є" with planned outage 10:00–12:00!
    assert!(reply.contains("10:00"), "reply={reply}");
    assert!(reply.contains("12:00"), "reply={reply}");
    assert!(!reply.contains("світло точно є"));
}

#[tokio::test]
async fn verified_schedule_evidence_overrides_hallucinated_prose_and_attaches_canonical_group() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    let now = Utc.with_ymd_and_hms(2026, 4, 20, 7, 0, 0).unwrap();

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, args, _| match name {
            "get_schedule" => {
                // Verify argument normalization: "черга 4.1" -> "4.1"
                assert_eq!(args["group"].as_str(), Some("4.1"));
                sample_group_schedule_result("dtek-krem", "GPV4.1", "2026-04-20", &[9, 10, 11, 12])
            }
            _ => json!({ "structuredContent": { "ok": true, "data": {} } }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    // Model calls get_schedule with raw "черга 4.1" and then HALLUCINATES "Світло є весь день!"
    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call(
            "c_sched",
            "get_schedule",
            json!({ "source_id": "dtek-krem", "group": "черга 4.1" }),
        ),
        _ => openai_text("Сьогодні світло є весь день без відключень!"),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(now),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(
                123,
                false,
                "Який графік Київщина черга 4.1 сьогодні?",
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();

    // Hallucinated text MUST be overridden by verified schedule 08:00–12:00!
    assert!(reply.text.contains("08:00"), "reply={}", reply.text);
    assert!(reply.text.contains("12:00"), "reply={}", reply.text);
    assert!(!reply.text.contains("весь день"));
    assert_eq!(
        reply.group,
        Some(AssistantGroupCandidate {
            source_id: "dtek-krem".to_owned(),
            group: "GPV4.1".to_owned(),
        })
    );
    assert!(reply.address.is_none());
}

#[tokio::test]
async fn prose_only_group_or_address_never_emits_action_buttons() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|_, _, _| json!({ "structuredContent": { "ok": true, "data": {} } })),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    // Model mentions a group and address purely in prose without calling MCP tools.
    let oa = MockOpenAiResponder::new(Arc::new(|_, _| {
        openai_text("Ймовірно, для м. Київ, вул. Хрещатик, 1 це Черга 5.2 (dtek-kem). Світло точно буде о 12:00.")
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(123, false, "Розкажи про черги", CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(reply.address.is_none());
    assert!(reply.group.is_none());
    assert!(reply.choices.is_none());
    assert_eq!(reply.text, AssistantReplyEvidence::UNKNOWN_POWER_STATUS);
}

#[tokio::test]
async fn missing_tomorrow_never_reuses_today_and_survives_kyiv_midnight_clarification() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    // 2026-04-20 20:55 UTC = 2026-04-20 23:55 Kyiv (UTC+3).
    let clock = TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 20, 55, 0).unwrap());

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, _args, _| match name {
            "resolve_location" => json!({
                "structuredContent": {
                    "lookup_status": "matched",
                    "has_more": false,
                    "matches": [{
                        "enabled": true,
                        "source_id": "dtek-krem",
                        "source_label": "Київська область"
                    }]
                }
            }),
            // Only 2026-04-20 exists; 2026-04-21 is NOT published yet!
            "get_schedule" => {
                sample_group_schedule_result("dtek-krem", "GPV4.1", "2026-04-20", &[10, 11])
            }
            _ => json!({ "structuredContent": {} }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        // Turn 1: user asks "Графік на завтра черга 4.1" without region -> assistant asks region.
        0 => openai_text("Уточніть, будь ласка, область або місто для черги 4.1."),
        // Turn 2 (after midnight): user clarifies "Київська область" -> model fetches schedule and hallucinates.
        1 => openai_tool_call(
            "c_tmr",
            "get_schedule",
            json!({ "source_id": "dtek-krem", "group": "4.1" }),
        ),
        _ => openai_text("На 21.04 відключень 09:00–11:00."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        clock.clone(),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);

    // Turn 1 at 23:55 Kyiv on 2026-04-20 -> locks requested day 2026-04-21.
    let _r1 = client
        .reply(
            &opts,
            123,
            false,
            "Графік на завтра черга 4.1",
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Advance clock past Kyiv midnight to 2026-04-21 00:05 Kyiv (2026-04-20 21:05 UTC)!
    clock.set(Utc.with_ymd_and_hms(2026, 4, 20, 21, 5, 0).unwrap());

    // Turn 2: clarification "Київська область" must STILL request 2026-04-21 (NOT drift to 2026-04-22 or reuse 2026-04-20)!
    let r2 = client
        .reply(
            &opts,
            123,
            false,
            "Київська область",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(r2.contains("21.04.2026"), "r2={r2}");
    assert!(
        r2.contains("ще не опублікован") || r2.contains("немає"),
        "Must report missing 2026-04-21 rather than reusing 2026-04-20: r2={r2}"
    );
    assert!(!r2.contains("09:00"));
}

#[tokio::test]
async fn operator_contacts_guardrail_replaces_fabricated_phone_with_verified_directory() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, args, _| match name {
            "resolve_location" => json!({
                "structuredContent": {
                    "lookup_status": "matched",
                    "has_more": false,
                    "matches": [{
                        "enabled": true,
                        "source_id": "dtek-dnem",
                        "source_label": "ДТЕК Дніпровські електромережі"
                    }]
                }
            }),
            "get_operator_contacts" => {
                assert_eq!(args["source_id"].as_str(), Some("dtek-dnem"));
                json!({
                    "structuredContent": {
                        "source_id": "dtek-dnem",
                        "status": "available",
                        "verified_at": "2026-04-20",
                        "operator_name": "ДТЕК Дніпровські електромережі",
                        "phones": ["0800 301 497", "+38 (056) 790-99-00"],
                        "contact_page_url": "https://www.dtek-dnem.com.ua/ua/contacts"
                    }
                })
            }
            _ => json!({ "structuredContent": {} }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    // Model fabricates a fake phone number!
    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call(
            "c_contacts",
            "get_operator_contacts",
            json!({ "source_id": "dtek-dnem" }),
        ),
        _ => openai_text("Телефонуйте в Кривому Розі: 0800 999 999."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);
    let reply = client
        .reply(
            &opts,
            123,
            false,
            "Який номер телефону оператора в Кривому Розі?",
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(reply.contains("0800 301 497"), "reply={reply}");
    assert!(
        !reply.contains("0800 999 999"),
        "fabricated phone leaked: {reply}"
    );
}

#[tokio::test]
async fn durable_power_focus_survives_client_restart() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("context.db");
    let now = Utc.with_ymd_and_hms(2026, 4, 20, 8, 0, 0).unwrap();
    let make_client = || {
        PowerMcpAssistantClient::for_wiremock_tests(
            TestClock::new(now),
            Arc::new(AssistantConversationContextStore),
        )
        .unwrap()
    };

    let client = make_client();
    let mut before = Conversation::new(now);
    before.scope = Some("test-scope".to_owned());
    before.power_status_intent = true;
    before.power_focus = PowerQuestion::Restore;
    client
        .persist_stored_context(&before, &path, 555, Duration::from_secs(3600))
        .await;

    let mut after = Conversation::new(now);
    make_client()
        .restore_stored_context(
            &mut after,
            &path,
            555,
            "test-scope",
            now,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(after.power_status_intent);
    assert_eq!(after.power_focus, PowerQuestion::Restore);

    // Legacy readers/writers may omit the new field. Restore the old default.
    before.power_focus = PowerQuestion::Current;
    client
        .persist_stored_context(&before, &path, 555, Duration::from_secs(3600))
        .await;
    make_client()
        .restore_stored_context(
            &mut after,
            &path,
            555,
            "test-scope",
            now,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(after.power_status_intent);
    assert_eq!(after.power_focus, PowerQuestion::Current);
}

#[tokio::test]
async fn durable_structured_context_survives_client_restart_and_respects_reset_and_scope() {
    let dir = TempDir::new().unwrap();
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    let now = Utc.with_ymd_and_hms(2026, 4, 20, 8, 0, 0).unwrap();
    let clock = TestClock::new(now);

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 555, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|name, _args, _| match name {
            "address_preview" => sample_address_preview_result(
                "dtek-krem",
                "м. Бровари",
                "вул. Київська",
                "10",
                "GPV3.2",
                "2026-04-20",
                &[14, 15],
            ),
            _ => json!({ "structuredContent": { "ok": true, "data": {} } }),
        }),
    );
    let mcp_calls = Arc::clone(&mcp.tool_calls);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa = MockOpenAiResponder::new(Arc::new(|_req, _seq| {
        openai_text("Черга 3.2, відключення 13:00–15:00.")
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let mut opts = test_options(&openai_server, &mcp_server);
    opts.data_directory = dir.path().to_path_buf();

    let chosen = AssistantAddressCandidate {
        source_id: "dtek-krem".to_owned(),
        settlement: "м. Бровари".to_owned(),
        street: "вул. Київська".to_owned(),
        building: "10".to_owned(),
    };

    // Client 1 resolves address and persists structured context to SQLite.
    let client1 = PowerMcpAssistantClient::for_wiremock_tests(
        clock.clone(),
        Arc::new(AssistantConversationContextStore),
    )
    .unwrap();
    let r1 = client1
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(
                555,
                false,
                "Графік для цієї адреси",
                CancellationToken::new(),
            )
            .with_chosen_address(Some(chosen.clone())),
        )
        .await
        .unwrap();
    assert_eq!(r1.address, Some(chosen.clone()));
    assert!(r1.text.contains("13:00"));
    assert!(dir
        .path()
        .join("assistant-conversation-context.db")
        .exists());

    // Client 2 (fresh instance simulating restart) restores address on continuation turn!
    let client2 = PowerMcpAssistantClient::for_wiremock_tests(
        clock.clone(),
        Arc::new(AssistantConversationContextStore),
    )
    .unwrap();
    let calls_before = mcp_calls.lock().len();
    let r2 = client2
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(555, false, "А коли буде світло?", CancellationToken::new()),
        )
        .await
        .unwrap();
    assert!(mcp_calls.lock().len() > calls_before);
    assert_eq!(r2.address, Some(chosen.clone()));

    // Verify stored_catalogue_for_test works & reset deletes SQLite context cleanly.
    let _cat = client2.stored_catalogue_for_test(555).await;
    client2
        .reset(555, CancellationToken::new(), Some(&opts))
        .await
        .unwrap();

    // After reset, fresh Client 3 does NOT restore the deleted address.
    let db_path = PowerMcpAssistantClient::context_path_for(&opts).unwrap();
    let scope = compute_scope_hash(
        false,
        &Url::parse(&opts.power_mcp_url).unwrap(),
        &opts.power_mcp_token,
        &opts.open_ai_model,
        &Url::parse(&opts.open_ai_chat_completions_url).unwrap(),
        &opts.open_ai_api_key,
    );
    let after_reset = AssistantConversationContextStore::load(&db_path, 555, &scope, now)
        .await
        .unwrap();
    assert!(after_reset.is_none());
}

#[tokio::test]
async fn scoped_stats_retries_once_and_uncached_street_triggers_warmer() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let stats_attempts = Arc::new(AtomicUsize::new(0));
    let stats_attempts_c = Arc::clone(&stats_attempts);
    let search_attempts = Arc::new(AtomicUsize::new(0));
    let search_attempts_c = Arc::clone(&search_attempts);

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 777, "read_only": true, "role": "admin" }),
        all_mcp_tools_with_unknown(),
        Arc::new(move |name, _args, _| match name {
            "source_building_stats" => {
                let n = stats_attempts_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    json!({
                        "isError": true,
                        "content": [{
                            "type": "text",
                            "text": "MCP query capacity reached; retry shortly"
                        }]
                    })
                } else {
                    json!({
                        "structuredContent": {
                            "source_id": "dtek-kyiv-oblast",
                            "source_label": "Київська область",
                            "complete": true,
                            "exact": true,
                            "total_buildings": 1234
                        }
                    })
                }
            }
            "search_addresses" => {
                let n = search_attempts_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    json!({
                        "structuredContent": {
                            "matches": [],
                            "catalog_streets": [{
                                "match_kind": "exact_street",
                                "houses_cached": false,
                                "source_id": "dtek-kyiv-oblast",
                                "settlement": "м. Бровари",
                                "street": "вул. Нова"
                            }]
                        }
                    })
                } else {
                    json!({
                        "structuredContent": {
                            "ambiguous": false,
                            "has_more": false,
                            "matches": [{
                                "match_kind": "exact_normalized",
                                "source_id": "dtek-kyiv-oblast",
                                "settlement": "м. Бровари",
                                "street": "вул. Нова",
                                "building": "5"
                            }]
                        }
                    })
                }
            }
            "address_preview" => sample_address_preview_result(
                "dtek-kyiv-oblast",
                "м. Бровари",
                "вул. Нова",
                "5",
                "GPV2.1",
                "2026-04-20",
                &[8],
            ),
            _ => json!({ "structuredContent": { "ok": true, "data": {} } }),
        }),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    struct CountingWarmer(Arc<AtomicUsize>);
    impl StreetWarmer for CountingWarmer {
        fn warm_street<'a>(
            &'a self,
            source_id: &'a str,
            settlement: &'a str,
            street: &'a str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<bool, AssistantError>> {
            assert_eq!(source_id, "dtek-kyiv-oblast");
            assert_eq!(settlement, "м. Бровари");
            assert_eq!(street, "вул. Нова");
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        }
    }

    let oa = MockOpenAiResponder::new(Arc::new(|_req, seq| match seq {
        0 => openai_tool_call(
            "c_stats",
            "source_building_stats",
            json!({ "source_id": "dtek-kyiv-oblast" }),
        ),
        1 => openai_text("У Київській області 1234 будинків."),
        2 => openai_tool_call(
            "c_search",
            "search_addresses",
            json!({ "source_id": "dtek-kyiv-oblast", "settlement": "м. Бровари", "street": "вул. Нова", "building": "5" }),
        ),
        _ => openai_text("Знайшов адресу м. Бровари, вул. Нова, 5."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);

    // 1. Scoped building stats retries once on transient capacity error!
    let r_stats = client
        .reply(
            &opts,
            777,
            true,
            "Скільки будинків у Київській області?",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(r_stats.contains("1234"));
    assert_eq!(stats_attempts.load(Ordering::SeqCst), 2);

    // 2. Uncached exact catalog street invokes warmer callback and retries search!
    let warmed = Arc::new(AtomicUsize::new(0));
    let r_addr = client
        .reply_with_address(
            &opts,
            AssistantReplyRequest::new(
                777,
                true,
                "Бровари, вул. Нова, 5",
                CancellationToken::new(),
            )
            .with_street_warmer(Some(Arc::new(CountingWarmer(Arc::clone(&warmed))))),
        )
        .await
        .unwrap();
    assert_eq!(warmed.load(Ordering::SeqCst), 1);
    assert_eq!(search_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        r_addr.address,
        Some(AssistantAddressCandidate {
            source_id: "dtek-kyiv-oblast".to_owned(),
            settlement: "м. Бровари".to_owned(),
            street: "вул. Нова".to_owned(),
            building: "5".to_owned(),
        })
    );
}

#[tokio::test]
async fn cancellation_mid_turn_leaves_user_conversation_usable() {
    let openai_server = MockServer::start().await;
    let mcp_server = MockServer::start().await;

    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        Arc::new(|_, _, _| json!({ "structuredContent": { "ok": true, "data": {} } })),
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&mcp_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mcp_server)
        .await;

    let oa_calls = Arc::new(AtomicUsize::new(0));
    let oa_calls_c = Arc::clone(&oa_calls);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &Request| {
            let n = oa_calls_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(3))
                    .set_body_json(openai_text("slow"))
            } else {
                ResponseTemplate::new(200).set_body_json(openai_text("Швидка відповідь."))
            }
        })
        .mount(&openai_server)
        .await;

    let client = PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(Utc.with_ymd_and_hms(2026, 4, 20, 10, 0, 0).unwrap()),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap();
    let opts = test_options(&openai_server, &mcp_server);

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        trigger.cancel();
    });
    let err = client
        .reply(&opts, 123, false, "Перший запит", cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, AssistantError::Cancelled));

    // Subsequent turn for the same user works cleanly!
    let ok = client
        .reply(&opts, 123, false, "Другий запит", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(ok, "Швидка відповідь.");
}

#[test]
fn transient_read_retry_only_for_unavailable_lookup_or_capacity() {
    let unavailable =
        json!({"isError": true, "structuredContent": {"lookup_status": "unavailable"}});
    assert!(should_retry_transient_read(
        "search_addresses",
        &unavailable
    ));
    assert!(!should_retry_transient_read(
        "source_building_stats",
        &unavailable
    ));
    let capacity = json!({"isError": true, "content": [{"type": "text", "text": "MCP query capacity reached; retry shortly"}]});
    assert!(should_retry_transient_read("address_state", &capacity));
    let ok = json!({"structuredContent": {"lookup_status": "unavailable"}});
    assert!(!should_retry_transient_read("search_addresses", &ok));
    let other = json!({"isError": true, "content": [{"type": "text", "text": "denied"}]});
    assert!(!should_retry_transient_read("get_schedule", &other));
}

#[test]
fn ambiguous_settlement_produces_clarification_buttons_with_follow_up() {
    use super::evidence_helpers::build_location_choices;
    let now = Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
    let mut session = Conversation::new(now);
    session.source_catalogue.insert(
        "dtek-dnem".to_owned(),
        "Дніпро та Дніпропетровська область".to_owned(),
    );
    session
        .source_catalogue
        .insert("dtek-krem".to_owned(), "Київська область".to_owned());
    let result = json!({"structuredContent": {
        "lookup_status": "needs_selection",
        "has_more": false,
        "matches": [
            {"enabled": true, "source_id": "dtek-dnem", "settlement": "Соснівка"},
            {"enabled": true, "source_id": "dtek-krem", "settlement": "Соснівка"}
        ]
    }});
    let (text, choices) =
        build_location_choices(&session, &result, "Соснівка Кольорова 44").unwrap();
    assert!(text.contains("1. Соснівка — Дніпро та Дніпропетровська область"));
    assert_eq!(choices.options.len(), 2);
    assert!(choices.options[0].address.is_none());
    assert_eq!(
        choices.options[1].follow_up.as_deref(),
        Some("Соснівка Кольорова 44 (Соснівка, Київська область)")
    );
    // A single match or a non-selection status never yields buttons.
    let matched = json!({"structuredContent": {"lookup_status": "matched", "matches": [{}, {}]}});
    assert!(build_location_choices(&session, &matched, "x").is_none());
}

#[test]
fn group_buttons_require_hourly_data_for_the_requested_source_and_group() {
    let args = json!({"source_id": "dtek-kyiv", "group": "9.1"});
    let mut schedule = sample_group_schedule_result("dtek-kyiv", "GPV9.1", "2026-12-12", &[9]);
    assert!(has_published_group(&args, &schedule));
    assert!(!has_published_group(
        &json!({"source_id": "dtek-kyiv-oblast", "group": "9.1"}),
        &schedule,
    ));
    schedule["structuredContent"]["freshness"] = json!({"is_stale": true});
    assert!(!has_published_group(&args, &schedule));
    schedule["structuredContent"]["freshness"] = json!({"is_stale": false});
    schedule["structuredContent"]["days"][0]["groups"]["GPV9.1"]["hours"] = json!({});
    assert!(!has_published_group(&args, &schedule));
    schedule["structuredContent"]["days"] = json!([]);
    assert!(!has_published_group(&args, &schedule));
}

async fn clarification_servers(handler: ToolHandler) -> (MockServer, MockServer) {
    let openai = MockServer::start().await;
    let power = MockServer::start().await;
    let mcp = MockMcpResponder::new(
        json!({ "telegram_id": 123, "read_only": true, "role": "user" }),
        all_mcp_tools_with_unknown(),
        handler,
    );
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(mcp)
        .mount(&power)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&power)
        .await;
    (openai, power)
}

fn clarification_client() -> PowerMcpAssistantClient {
    let now = Utc.with_ymd_and_hms(2026, 12, 12, 10, 0, 0).unwrap();
    PowerMcpAssistantClient::for_wiremock_tests(
        TestClock::new(now),
        Arc::new(NoopAssistantContextStore),
    )
    .unwrap()
}

fn question(text: &str) -> AssistantReplyRequest {
    AssistantReplyRequest::new(123, false, text, CancellationToken::new())
}

#[tokio::test]
async fn personal_power_questions_verify_saved_houses_and_preserve_the_choice() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "address_preview");
        let building = args["building"].as_str().unwrap();
        let mut reply = sample_address_preview_result(
            "dtek-kyiv",
            "",
            "вул. Миру",
            building,
            "GPV1.1",
            "2026-12-12",
            &[13, 14, 19],
        );
        let data = &mut reply["structuredContent"];
        data["address_label"] = json!(format!("вул. Миру, {building}"));
        data["state"]["address"] = args.clone();
        data["state"]["outage"] = json!({"reported":false});
        data["state"]["lines"][0]["schedule"]["days"][0]["hours"]["19"] = json!("second");
        reply
    }))
    .await;
    let opts = test_options(&openai, &power);
    let house = |num: &str| AssistantAddressCandidate {
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "вул. Миру".into(),
        building: num.into(),
    };
    let client = clarification_client();
    let ask = |q| question(q).with_address_hints(vec![house("7")]);
    for (q, expected) in [
        ("Коли у мене відключать світло?", "18:30–19:00"),
        ("А коли дадуть світло?", "до 14:00"),
        ("Коли закінчиться відключення?", "до 14:00"),
        ("До котрої не буде світла?", "до 14:00"),
        ("А світло де?", "12:00–14:00"),
        ("Чи є у мене світло?", "12:00–14:00"),
        ("Коли сьогодні вимкнуть світло?", "18:30–19:00"),
        ("Через скільки вимкнуть?", "18:30–19:00"),
        ("Когда у меня отключат свет?", "18:30–19:00"),
    ] {
        let r = client.reply_with_address(&opts, ask(q)).await.unwrap();
        assert!(
            r.text.contains(expected) && r.text.contains("Миру, 7"),
            "{q}: {}",
            r.text
        );
    }
    let client = clarification_client();
    let many =
        question("Коли у мене відключать світло?").with_address_hints(vec![house("7"), house("9")]);
    let r = client.reply_with_address(&opts, many).await.unwrap();
    let options = r.choices.unwrap().options;
    assert_eq!(options.len(), 2);
    let chosen = &options[1];
    let r = client
        .reply_with_address(
            &opts,
            question(&chosen.label).with_chosen_address(chosen.address.clone()),
        )
        .await
        .unwrap();
    assert!(
        r.text.contains("Миру, 9") && r.text.contains("18:30–19:00"),
        "{}",
        r.text
    );
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[test]
fn saved_place_never_overrides_an_explicit_destination_or_setup() {
    for q in [
        "Коли вимкнуть світло у Броварах?",
        "Коли у мене відключать світло на Миру 15?",
        "Коли вимкнуть світло для групи 3.2?",
        "Повідомляй коли вимкнуть світло",
        "Додай адресу",
        "Коли світло на роботі?",
        "Коли вимкнуть світло у мами?",
    ] {
        assert!(!conversation::plain_power_question(q), "{q}");
    }
}

#[tokio::test]
async fn saved_queue_and_mixed_targets_use_fresh_verified_hours() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        assert_eq!(args["source_id"], "dtek-kyiv");
        assert_eq!(args["group"], "1.1");
        sample_group_schedule_result("dtek-kyiv", "GPV1.1", "2026-12-12", &[8, 17])
    }))
    .await;
    let opts = test_options(&openai, &power);
    let group = AssistantGroupCandidate {
        source_id: "dtek-kyiv".into(),
        group: "GPV1.1".into(),
    };
    for mixed in [false, true] {
        let client = clarification_client();
        let ask = |q| question(q).with_group_hints(vec![group.clone()]);
        let mut request = ask("Коли відключать світло?");
        if mixed {
            request = request.with_address_hints(vec![AssistantAddressCandidate {
                source_id: "dtek-kyiv".into(),
                settlement: String::new(),
                street: "Миру".into(),
                building: "9".into(),
            }]);
        }
        let mut r = client.reply_with_address(&opts, request).await.unwrap();
        if mixed {
            let choices = r.choices.unwrap();
            assert_eq!(choices.options.len(), 2);
            r = client
                .reply_with_address(&opts, ask(choices.options[1].follow_up.as_deref().unwrap()))
                .await
                .unwrap();
        }
        assert_eq!(r.group, Some(group.clone()));
        assert!(
            r.text.contains("16:00") && !r.text.contains("07:00"),
            "{}",
            r.text
        );
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn group_9_1_offers_kyiv_city_and_dnipro_and_click_fetches_the_selected_schedule() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| match name {
        "list_sources" => json!({"structuredContent": {"sources": [
            {"id": "dtek-kyiv", "enabled": true},
            {"id": "dtek-kyiv-oblast", "enabled": true},
            {"id": "dtek-dnipro", "enabled": true},
            {"id": "dtek-dnipro", "enabled": true},
            {"id": "dtek-odesa", "enabled": false},
            {"id": "dtek-donetsk", "enabled": true},
            {"id": "mykolaiv", "enabled": true}
        ]}}),
        "get_schedule" => {
            let id = args["source_id"].as_str().unwrap();
            assert_eq!(args["group"], "9.1");
            match id {
                "dtek-kyiv" | "dtek-dnipro" => {
                    sample_group_schedule_result(id, "GPV9.1", "2026-12-12", &[9, 10])
                }
                "dtek-kyiv-oblast" => json!({"isError": true}),
                "dtek-donetsk" => json!({"structuredContent": {"availability": "pending"}}),
                "mykolaiv" => {
                    let mut old = sample_group_schedule_result(id, "GPV9.1", "2026-12-12", &[9]);
                    old["structuredContent"]["days"] = json!([]);
                    old
                }
                _ => panic!("disabled or unexpected source"),
            }
        }
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let reply = client
        .reply_with_address(&opts, question("група 9.1"))
        .await
        .unwrap();
    assert!(reply.group.is_none() && reply.address.is_none());
    let choices = reply.choices.unwrap();
    let labels: Vec<_> = choices.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Київ", "Дніпро та Дніпропетровська область"]);
    assert!(openai.received_requests().await.unwrap().is_empty());
    let follow_up = choices.options[0].follow_up.as_deref().unwrap();
    assert_eq!(follow_up, "група 9.1, Київ");

    let selected = client
        .reply_with_address(&opts, question(follow_up))
        .await
        .unwrap();
    assert_eq!(selected.group.unwrap().source_id, "dtek-kyiv");
    assert!(openai.received_requests().await.unwrap().is_empty());
    assert!(selected.choices.is_none());
    assert!(selected.text.contains("08:00–10:00"), "{}", selected.text);
}

#[tokio::test]
async fn group_lookup_failures_never_restore_unverified_buttons() {
    let (openai, power) = clarification_servers(Arc::new(|_, _, _| json!({"isError": true}))).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let reply = client
        .reply_with_address(&opts, question("GPV9.1"))
        .await
        .unwrap();
    assert!(reply.choices.is_none() && reply.group.is_none());
    assert!(reply.clear_previous_actions);
    assert!(reply.text.contains("9.1") && reply.text.contains("область"));
    assert!(!reply.text.contains("Київ"));
}

#[tokio::test]
async fn initial_ambiguous_settlement_lookup_is_used_without_a_second_model_lookup() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, seq| {
        assert_eq!(name, "resolve_location");
        if seq == 0 {
            assert_eq!(args["query"], "Соснівка");
            return json!({"isError":true, "structuredContent":{
                "lookup_status":"unavailable", "reason":"read_limit"
            }});
        }
        assert_eq!(seq, 1);
        assert!(args["query"].as_str().unwrap().starts_with("Соснівка Київська область"));
        json!({"structuredContent": {
            "lookup_status": "needs_selection",
            "matches": [
                {"source_id":"dtek-dnipro","source_label":"Дніпро та Дніпропетровська область","settlement":"с. Соснівка","enabled":true},
                {"source_id":"dtek-kyiv-oblast","source_label":"Київська область","settlement":"с. Соснівка","enabled":true}
            ]
        }})
    })).await;
    let opts = test_options(&openai, &power);
    let reply = clarification_client()
        .reply_with_address(&opts, question("Соснівка"))
        .await
        .unwrap();
    let choices = reply.choices.unwrap();
    assert_eq!(choices.options.len(), 2);
    assert!(choices.options[1]
        .follow_up
        .as_deref()
        .unwrap()
        .contains("Київська область"));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn subscription_group_and_region_work_in_either_order_without_guessing() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| match name {
        "list_sources" => json!({"structuredContent": {"sources": [
            {"id": "dtek-kyiv", "enabled": true},
            {"id": "dtek-dnipro", "enabled": true}
        ]}}),
        "resolve_location" => {
            assert_eq!(args["query"], "Киев");
            json!({"structuredContent": {
                "lookup_status": "matched", "has_more": false,
                "matches": [{"source_id": "dtek-kyiv", "enabled": true, "source_label": "Київ"}]
            }})
        }
        "get_schedule" => {
            assert_eq!(args["group"], "18.1");
            sample_group_schedule_result(
                args["source_id"].as_str().unwrap(),
                "GPV18.1",
                "2026-12-12",
                &[8],
            )
        }
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let ask_region = client
        .reply_with_address(&opts, question("Підпиши мене на групу 18.1"))
        .await
        .unwrap();
    assert_eq!(ask_region.choices.unwrap().options.len(), 2);
    let selected = client
        .reply_with_address(&opts, question("Киев"))
        .await
        .unwrap();
    let group = selected.group.unwrap();
    assert_eq!(
        (group.source_id.as_str(), group.group.as_str()),
        ("dtek-kyiv", "GPV18.1")
    );
    assert!(!selected.text.contains("GPV"));
    assert!(selected.text.contains(CHOOSE_CHAT));
    let by_button = clarification_client();
    let ask = by_button
        .reply_with_address(&opts, question("Додай 18.1"))
        .await
        .unwrap();
    let choices = ask.choices.unwrap();
    let follow_up = choices.options[0].follow_up.as_deref().unwrap();
    let chosen = by_button
        .reply_with_address(&opts, question(follow_up))
        .await
        .unwrap();
    assert_eq!(chosen.text, selected.text);
    assert!(openai.received_requests().await.unwrap().is_empty());

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(MockOpenAiResponder::new(Arc::new(|_, _| {
            openai_text("Уточніть номер групи.")
        })))
        .mount(&openai)
        .await;
    let other = clarification_client();
    let city = other
        .reply_with_address(&opts, question("Киев"))
        .await
        .unwrap();
    assert!(city.address.is_none() && city.group.is_none());
    let reply = other
        .reply_with_address(&opts, question("Добавь группу 18.1"))
        .await
        .unwrap();
    assert_eq!(reply.group, Some(group));
    assert_eq!(openai.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn exact_address_variants_require_choice_and_the_selected_house_is_rechecked() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| match name {
        "search_addresses" => json!({"structuredContent": {
            "ambiguous": true, "has_more": false,
            "matches": [
                {"match_kind":"exact_normalized", "source_id":"dtek-kyiv", "settlement":"",
                 "street":"вул. Соборна", "building":"4Б"},
                {"match_kind":"exact_normalized", "source_id":"dtek-kyiv", "settlement":"",
                 "street":"просп. Соборний", "building":"4Б"}
            ]
        }}),
        "address_preview" => {
            assert_eq!(args["street"], "просп. Соборний");
            assert_eq!(args["building"], "4Б");
            let mut result = sample_address_preview_result(
                "dtek-kyiv",
                "",
                "просп. Соборний",
                "4Б",
                "GPV3.1",
                "2026-12-12",
                &[8],
            );
            let mut second = result["structuredContent"]["state"]["lines"][0].clone();
            second["label"] = json!("Друга лінія");
            second["group"] = json!("GPV3.2");
            second["group_name"] = json!("Черга 3.2");
            result["structuredContent"]["state"]["lines"]
                .as_array_mut()
                .unwrap()
                .push(second);
            result
        }
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let oa = MockOpenAiResponder::new(Arc::new(|_, seq| match seq {
        0 => openai_tool_call(
            "find",
            "search_addresses",
            json!({"query": "Київ Соборна 4Б"}),
        ),
        1 => openai_tool_call(
            "guess",
            "address_preview",
            json!({
                "source_id":"dtek-kyiv","settlement":"","street":"вул. Соборна","building":"4Б"
            }),
        ),
        _ => openai_text("Я вже підключив сповіщення."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai)
        .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let variants = client
        .reply_with_address(&opts, question("Добавь Киев Соборная 4Б"))
        .await
        .unwrap();
    assert!(variants.address.is_none() && variants.group.is_none());
    let choices = variants.choices.unwrap();
    assert_eq!(choices.options.len(), 2);
    assert!(
        choices.options[0].label.contains("вул.") && choices.options[1].label.contains("просп.")
    );
    let second = choices.options[1].address.clone();
    let reply = client
        .reply_with_address(
            &opts,
            question("Графік за цією адресою").with_chosen_address(second.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reply.address, second);
    assert!(reply.group.is_none() && reply.choices.is_none());
    assert!(!reply.text.contains("підключив"), "{}", reply.text);
    assert!(
        reply.text.contains("3.1") && reply.text.contains("3.2"),
        "{}",
        reply.text
    );
}

#[test]
fn pending_wrong_source_and_conflicting_preview_identity_never_confirm_a_house() {
    assert!(evidence_helpers::mentions_building(
        "Київ, вул. Нова 4-Б",
        "4/б"
    ));
    for question in [
        "Київ, вул. Нова",
        "Київ Нова 14",
        "Київ Нова 4-А",
        "Київ Нова 4а",
    ] {
        assert!(!evidence_helpers::mentions_building(question, "4"));
    }
    let mut session = Conversation::new(Utc::now());
    let mut result = sample_address_preview_result(
        "dtek-kyiv",
        "",
        "вул. Тестова",
        "10",
        "GPV3.1",
        "2026-12-12",
        &[9],
    );
    let args =
        json!({"source_id":"dtek-kyiv","settlement":"","street":"вул. Тестова","building":"10"});
    for status in ["pending", "unavailable", "not_found", "needs_selection"] {
        result["structuredContent"]["lookup_status"] = json!(status);
        assert!(
            remember_address_candidates(&mut session, "address_preview", &args, &result).is_none()
        );
    }
    result["structuredContent"]["lookup_status"] = json!("matched");
    result["structuredContent"]["state"]["address"] =
        json!({"source_id":"dtek-kyiv","settlement":"","street":"вул. Тестова","building":"10А"});
    assert!(remember_address_candidates(&mut session, "address_preview", &args, &result).is_none());
    let search = json!({"structuredContent": {
        "ambiguous": false,"has_more": false,
        "matches":[{"source_id":"dtek-dnipro","match_kind":"exact_normalized","settlement":"Дніпро","street":"вул. Тестова","building":"10"}]
    }});
    assert!(
        remember_address_candidates(&mut session, "search_addresses", &args, &search).is_none()
    );
    assert!(session.address_candidates.is_empty());
}

#[test]
fn read_only_assistant_never_claims_setup_completed() {
    for phrase in [
        "Я підписав вас",
        "Подписка оформлена",
        "Адресу додано",
        "Вас підключено",
        "Буду надсилати графік",
    ] {
        assert!(conversation::claims_subscription_change(phrase), "{phrase}");
    }
    assert!(!conversation::claims_subscription_change(
        "Уточніть номер будинку або тип вулиці."
    ));
}

#[tokio::test]
async fn fresh_setup_does_not_reuse_old_city_and_wrong_number_cannot_reoffer_previous_group() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| match name {
        "list_sources" => json!({"structuredContent": {"sources": [
            {"id": "dtek-kyiv", "enabled": true}, {"id":"dtek-dnipro","enabled":true}
        ]}}),
        "get_schedule" => {
            let source = args["source_id"].as_str().unwrap();
            let number = args["group"].as_str().unwrap();
            sample_group_schedule_result(source, &format!("GPV{number}"), "2026-12-13", &[7])
        }
        "resolve_location" => json!({"structuredContent":{"lookup_status":"unknown"}}),
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let verified = client
        .reply_with_address(&opts, question("група 8.1, Київ"))
        .await
        .unwrap();
    assert_eq!(verified.group.unwrap().group, "GPV8.1");
    assert!(
        verified.text.contains("Київ · Група 8.1"),
        "{}",
        verified.text
    );
    assert!(!verified.text.contains("07:00"));

    let oa = MockOpenAiResponder::new(Arc::new(|_, seq| match seq {
        0 => openai_tool_call(
            "old",
            "get_schedule",
            json!({"source_id":"dtek-kyiv", "group":"8.1"}),
        ),
        _ => openai_text("Підключив групу 8.1."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai)
        .await;
    let wrong = client
        .reply_with_address(&opts, question("Київ група 999.9 підключи"))
        .await
        .unwrap();
    assert!(wrong.group.is_none() && wrong.address.is_none() && wrong.clear_previous_actions);
    assert!(
        wrong.text.contains("999.9") && wrong.text.contains("регіон"),
        "{}",
        wrong.text
    );
    assert!(!wrong.text.contains("8.1") && !wrong.text.contains("погодинний"));

    let new_group = client
        .reply_with_address(&opts, question("Додай групу 3.2"))
        .await
        .unwrap();
    assert!(new_group.group.is_none() && new_group.address.is_none());
    assert_eq!(new_group.choices.unwrap().options.len(), 2);
    assert!(new_group.text.contains("3.2") && new_group.text.contains("регіон"));
}

#[tokio::test]
async fn conflicting_dates_and_groups_ask_before_offering_a_subscription() {
    let (openai, power) =
        clarification_servers(Arc::new(|_, _, _| panic!("no lookups needed"))).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (request, detail) in [
        ("Коли не буде світла вчора завтра", "дату"),
        ("Коли відключення сьогодні 32 грудня?", "дату"),
        ("Покажи графік 31.02.2026", "дату"),
        ("Когда выключения сегодня 13 декабря?", "дату"),
        ("Підпиши на групу 1.1 або 2.1 в Києві", "кілька груп"),
        ("Подключи 8.1 и 3.2", "кілька груп"),
    ] {
        let reply = client
            .reply_with_address(&opts, question(request))
            .await
            .unwrap();
        assert!(reply.group.is_none() && reply.address.is_none() && reply.clear_previous_actions);
        assert!(reply.text.contains(detail), "{request} -> {}", reply.text);
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
    assert!(power.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn verified_setup_uses_catalogue_text_without_model_denials() {
    let (openai, power) = clarification_servers(Arc::new(|name, _, _| match name {
        "search_addresses" => json!({"structuredContent": {
            "ambiguous": false, "has_more": false,
            "matches": [{"match_kind":"exact_normalized", "source_id":"dtek-kyiv", "settlement":"",
                "street":"вул. Хрещатик", "building":"15"}]
        }}),
        "get_schedule" => sample_group_schedule_result("dtek-kyiv", "GPV8.1", "2026-12-13", &[8]),
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let oa = MockOpenAiResponder::new(Arc::new(|_, seq| match seq {
        0 => openai_tool_call(
            "group",
            "get_schedule",
            json!({"source_id":"dtek-kyiv","group":"8.1"}),
        ),
        _ => openai_text("Додати не можу, але адресу знайшов."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai)
        .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let home = client
        .reply_with_address(&opts, question("Додай адресу Київ вул. Хрещатик 15"))
        .await
        .unwrap();
    assert_eq!(home.address.unwrap().building, "15");
    assert!(openai.received_requests().await.unwrap().is_empty());
    assert_eq!(
        home.text,
        format!("Київ, вул. Хрещатик, буд. 15\n\n{CHOOSE_CHAT}")
    );
    let offer = client
        .reply_with_address(&opts, question("Підключи групу 8.1 у Києві"))
        .await
        .unwrap();
    assert_eq!(offer.group.unwrap().group, "GPV8.1");
    assert_eq!(offer.text, format!("Київ · Група 8.1\n\n{CHOOSE_CHAT}"));
}

#[tokio::test]
async fn city_and_number_fetch_verified_schedule_without_guessing_or_duplicate_heading() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        assert_eq!(args["source_id"], "dtek-dnipro");
        assert_eq!(args["group"], "3.2");
        let mut result =
            sample_group_schedule_result("dtek-dnipro", "GPV3.2", "2026-12-13", &[8, 9]);
        result["structuredContent"]["source_label"] = json!("Дніпро та Дніпропетровська область");
        result
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let reply = client
        .reply_with_address(&opts, question("Дніпро 3.2 завтра коли буде світло"))
        .await
        .unwrap();
    assert_eq!(reply.group.unwrap().group, "GPV3.2");
    assert_eq!(
        reply
            .text
            .matches("Дніпро та Дніпропетровська область")
            .count(),
        1
    );
    assert!(reply.text.contains("07:00–09:00"), "{}", reply.text);
    assert!(!reply.text.contains(CHOOSE_CHAT));
    let duration = client
        .reply_with_address(&opts, question("Скільки годин без світла загалом"))
        .await
        .unwrap();
    assert!(duration.text.contains("загалом 2 год"), "{}", duration.text);
    assert!(duration.text.contains("13.12.2026"), "{}", duration.text);
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn duration_question_keeps_its_goal_while_clarifying_city_and_group() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        assert_eq!(args["source_id"], "dtek-dnipro");
        assert_eq!(args["group"], "3.1");
        sample_group_schedule_result("dtek-dnipro", "GPV3.1", "2026-12-12", &[8, 9])
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let clarification = client
        .reply_with_address(&opts, question("Скільки годин без світла загалом"))
        .await
        .unwrap();
    assert_eq!(clarification.text, ASK_DURATION_GROUP);
    let reply = client
        .reply_with_address(&opts, question("Дніпро 3.1 сьогодні"))
        .await
        .unwrap();
    assert!(reply.text.contains("загалом 2 год"), "{}", reply.text);
    assert!(reply.text.contains("07:00–09:00"));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn direct_city_requests_keep_all_requested_dates_and_calculate_totals() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        assert_eq!(args["source_id"], "dtek-dnipro");
        assert_eq!(args["group"], "3.1");
        let mut result =
            sample_group_schedule_result("dtek-dnipro", "GPV3.1", "2026-12-12", &[8, 9]);
        let next = sample_group_schedule_result("dtek-dnipro", "GPV3.1", "2026-12-13", &[20]);
        result["structuredContent"]["days"]
            .as_array_mut()
            .unwrap()
            .push(next["structuredContent"]["days"][0].clone());
        result
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (request, expected, unexpected) in [
        ("Дніпро 3.1 вчора", "11.12.2026", "07:00"),
        ("А завтра?", "19:00–20:00", "07:00"),
        ("А на 12 грудня?", "07:00–09:00", "19:00"),
        ("Дніпро 3.1 на тиждень", "Уточніть", "07:00"),
        ("Сьогодні і завтра", "19:00–20:00", "11.12.2026"),
        ("Дніпро 3.1 сьогодні та завтра", "19:00–20:00", "11.12.2026"),
        (
            "Дніпро 3.1 скільки годин без світла?",
            "загалом 2 год",
            "19:00",
        ),
        (
            "Скільки годин завтра без світла в Дніпро 3.1?",
            "загалом 1 год",
            "07:00",
        ),
    ] {
        let reply = client
            .reply_with_address(&opts, question(request))
            .await
            .unwrap();
        assert!(reply.text.contains(expected), "{request} -> {}", reply.text);
        assert!(
            !reply.text.contains(unexpected),
            "{request} -> {}",
            reply.text
        );
        if request.contains("та завтра") {
            assert!(reply.text.contains("07:00–09:00"), "{}", reply.text);
        }
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn direct_city_correction_does_not_restore_a_previous_region_or_address() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        let source = args["source_id"].as_str().unwrap();
        let number = args["group"].as_str().unwrap();
        if source == "dtek-dnipro" && number == "3.2" {
            return json!({"structuredContent": {"source_id":source, "availability":"not_found"}});
        }
        sample_group_schedule_result(source, &format!("GPV{number}"), "2026-12-12", &[9])
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let kyiv = client
        .reply_with_address(&opts, question("Київ 8.1"))
        .await
        .unwrap();
    assert_eq!(kyiv.group.unwrap().source_id, "dtek-kyiv");
    let entry = client.inner.sessions.lock()[&123].clone();
    {
        let mut session = entry.gate.lock().await;
        session.owned_subscription_id = Some(42);
        session.address_origin = true;
        session.pending_address_query = Some("Київ вул. Тестова".to_owned());
        session.selected_group = None;
    }
    let missing = client
        .reply_with_address(&opts, question("Дніпро 3.2"))
        .await
        .unwrap();
    assert!(missing.group.is_none());
    {
        let session = entry.gate.lock().await;
        assert!(session.owned_subscription_id.is_none());
        assert!(session.pending_address_query.is_none());
        assert!(!session.address_origin);
    }
    let corrected = client
        .reply_with_address(&opts, question("3.1"))
        .await
        .unwrap();
    assert_eq!(corrected.group.unwrap().source_id, "dtek-dnipro");
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_setup_does_not_override_a_new_group_or_address_schedule_question() {
    let (openai, power) = clarification_servers(Arc::new(|name, _, _| match name {
        "get_schedule" => sample_group_schedule_result("dtek-kyiv", "GPV8.1", "2026-12-12", &[8]),
        "search_addresses" => {
            let mut result = sample_address_preview_result(
                "dtek-kyiv",
                "",
                "вул. Хрещатик",
                "15",
                "GPV4.1",
                "2026-12-12",
                &[15],
            );
            let data = &mut result["structuredContent"];
            let mut candidate = json!({
                "source_id": "dtek-kyiv", "settlement": "", "street": "вул. Хрещатик",
                "building": "15"
            });
            data["state"]["address"] = candidate.clone();
            candidate["match_kind"] = json!("exact_normalized");
            candidate["preview"] = json!({"state":data["state"]});
            json!({"structuredContent": {
                "ambiguous":false, "has_more":false, "matches":[candidate]
            }})
        }
        _ => panic!("unexpected tool {name}"),
    }))
    .await;
    let oa = MockOpenAiResponder::new(Arc::new(|_, seq| match seq {
        0 | 2 => openai_tool_call(
            "missing",
            "get_schedule",
            json!({"source_id":"dtek-kyiv", "group":"999.9"}),
        ),
        4 => openai_tool_call(
            "address",
            "search_addresses",
            json!({"query":"Київ вул. Хрещатик 15"}),
        ),
        _ => openai_text("Уточніть номер."),
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai)
        .await;
    let opts = test_options(&openai, &power);
    for (request, expected) in [
        ("Київ 8.1 покажи графік сьогодні", "07:00–08:00"),
        (
            "Покажи графік Київ вул. Хрещатик 15 сьогодні",
            "14:00–15:00",
        ),
    ] {
        let client = clarification_client();
        let failed = client
            .reply_with_address(&opts, question("Київ група 999.9 підключи"))
            .await
            .unwrap();
        assert!(failed.group.is_none() && failed.text.contains("999.9"));
        let reply = client
            .reply_with_address(&opts, question(request))
            .await
            .unwrap();
        assert!(reply.text.contains(expected), "{request} -> {}", reply.text);
        assert!(!reply.text.contains(CHOOSE_CHAT));
    }
}

#[test]
fn building_suffix_matches_spacing_and_keyboard_layout_but_preserves_numeric_separators() {
    for written in ["15а", "15 А", "15 А.", "15 / А", "15-А", "15A", "15 / A"] {
        let query = format!("Київ Хрещатик {written} завтра графік");
        assert!(
            evidence_helpers::mentions_building(&query, "15/А"),
            "{query}"
        );
        for other in ["15", "15б", "15/1", "5А"] {
            assert!(
                !evidence_helpers::mentions_building(&query, other),
                "{query} / {other}"
            );
        }
    }
    assert!(!evidence_helpers::mentions_building("Хрещатик 15/1", "151"));
    assert!(!evidence_helpers::mentions_building(
        "Хрещатик 15 / 1",
        "15"
    ));
    assert!(evidence_helpers::mentions_building(
        "Хрещатик 27 корп. 2",
        "27/к.2"
    ));
}

#[test]
fn address_context_does_not_promote_a_group_calendar_or_invented_house() {
    let mut session = Conversation::new(Utc::now());
    assert!(address_query::parse(&session, "15-А").is_none());
    session.pending_address_query = Some("Київ, вул. Хрещатик".to_owned());
    for unrelated in [
        "3.2",
        "група 8.1",
        "Дніпро 3.2 завтра",
        "13.12.2026",
        "дякую",
        "скільки годин без світла",
    ] {
        assert!(
            address_query::parse(&session, unrelated).is_none(),
            "{unrelated}"
        );
    }
    assert_eq!(
        address_query::remember_query("Київ, вул. Хрещатик 77", "Київ Хрещатик"),
        "Київ, вул. Хрещатик"
    );
    assert_eq!(
        address_query::remember_query("Київ, вул. Хрещатик 77А", "Київ Хрещатик 77 / A"),
        "Київ, вул. Хрещатик 77А"
    );
    assert!(!should_retry_transient_read(
        "search_addresses",
        &json!({
            "isError": true, "structuredContent":{"lookup_status":"unavailable", "reason":"read_limit"}
        })
    ));
}

#[tokio::test]
async fn city_street_and_number_across_three_messages_keep_the_setup_intent() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "search_addresses");
        let query = args["query"].as_str().unwrap().to_lowercase();
        assert!(query.contains("хрещатик"), "{args}");
        assert!(
            query.contains("київ") || args["source_id"] == "dtek-kyiv",
            "{args}"
        );
        assert!(query.contains("15"));
        json!({"structuredContent": {
            "ambiguous": false, "has_more": false,
            "matches": [{"match_kind":"exact_normalized", "source_id":"dtek-kyiv", "settlement":"",
                "street":"вул. Хрещатик", "building":"15-А"}]
        }})
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (input, detail) in [
        ("Додай адресу: Київ", "вулицю"),
        ("Хрещатик", "номер будинку"),
    ] {
        let reply = client
            .reply_with_address(&opts, question(input))
            .await
            .unwrap();
        assert!(
            reply.address.is_none() && reply.text.contains(detail),
            "{}",
            reply.text
        );
    }
    let reply = client
        .reply_with_address(&opts, question("15 / А"))
        .await
        .unwrap();
    assert!(reply.text.contains(CHOOSE_CHAT), "{}", reply.text);
    assert_eq!(reply.address.unwrap().building, "15-А");
    let reverse = clarification_client();
    for partial in ["Додай адресу: Хрещатик", "Київ"] {
        let reply = reverse
            .reply_with_address(&opts, question(partial))
            .await
            .unwrap();
        assert!(reply.address.is_none() && reply.text.contains("номер будинку"));
    }
    let reply = reverse
        .reply_with_address(&opts, question("15A"))
        .await
        .unwrap();
    assert_eq!(reply.address.unwrap().building, "15-А");
    assert!(reply.text.contains(CHOOSE_CHAT));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn address_day_and_house_correction_are_scoped_to_the_verified_street() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "search_addresses");
        let query = args["query"].as_str().unwrap();
        assert!(query.contains("Хрещатик"), "{args}");
        assert_eq!(args["source_id"], "dtek-kyiv");
        assert!(!query.contains("завтра") && !query.contains("графік"), "{args}");
        let (number,hour) = if query.ends_with("17") {
            assert!(!query.contains("15"));
            ("17", 8)
        } else { ("15-А", 15) };
        let mut preview = sample_address_preview_result("dtek-kyiv", "", "вул. Хрещатик", number,
            "GPV4.1", "2026-12-13", &[hour]);
        preview["structuredContent"]["state"]["address"] = json!({
            "source_id":"dtek-kyiv", "settlement":"", "street":"вул. Хрещатик", "building":number
        });
        json!({"structuredContent":{
            "ambiguous":false,"has_more":false,"matches":[{
                "source_id":"dtek-kyiv", "settlement":"", "street":"вул. Хрещатик",
                "building":number, "match_kind":"exact_normalized", "preview":{"state":preview["structuredContent"]["state"]}
            }]
        }})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (request, building, expected) in [
        ("Київ Хрещатик 15 / А завтра графік", "15-А", "14:00–15:00"),
        ("а 17?", "17", "07:00–08:00"),
    ] {
        let reply = client
            .reply_with_address(&opts, question(request))
            .await
            .unwrap();
        assert!(reply.text.contains(expected), "{request} -> {}", reply.text);
        assert_eq!(reply.address.unwrap().building, building);
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn merged_cached_house_and_uncached_street_are_both_options() {
    let (openai,power) = clarification_servers(Arc::new(|name,_,_|{
        assert_eq!(name,"search_addresses");
        json!({"structuredContent":{
            "lookup_status":"needs_selection","ambiguous":true,"has_more":false,
            "matches":[{"source_id":"dtek-kyiv", "settlement":"", "street":"вул. Нова",
                "building":"15", "match_kind":"exact_normalized"}],
            "catalog_streets":[{"source_id":"dtek-kyiv-oblast", "settlement":"м. Бровари", "street":"вул. Нова",
                "requested_building":"15", "match_kind":"exact_street"}]
        }})
    })).await;
    let opts = test_options(&openai, &power);
    let reply = clarification_client()
        .reply_with_address(&opts, question("вул. Нова 15"))
        .await
        .unwrap();
    assert!(reply.address.is_none());
    let list = reply.choices.unwrap().options;
    assert_eq!(list.len(), 2);
    assert!(list[0].address.is_some() && list[1].address.is_none());
    assert!(list[1].follow_up.as_deref().unwrap().contains("Бровари"));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn street_only_ambiguity_produces_choices_and_rechecks_the_chosen_street() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "search_addresses");
        if args["query"].as_str().unwrap().contains("просп.") {
            assert_eq!(args["source_id"], "dtek-kyiv");
            return json!({"structuredContent": {
                "ambiguous": false, "has_more": false,
                "matches": [{"match_kind":"exact_normalized", "source_id":"dtek-kyiv", "settlement":"",
                    "street":"просп. Соборний", "building":"15А"}]
            }});
        }
        json!({"structuredContent": {
            "lookup_status":"needs_selection", "reason":"select_street", "matches":[],
            "has_more":false, "clarification_fields":["street_choice"], "catalog_streets":[
                {"source_id":"dtek-kyiv", "settlement":"", "street":"вул. Соборна",
                 "match_kind":"suggested_street", "requested_building":"15А"},
                {"source_id":"dtek-kyiv", "settlement":"", "street":"просп. Соборний",
                 "match_kind":"suggested_street", "requested_building":"15А"}
            ]
        }})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let reply = client
        .reply_with_address(&opts, question("Додай адресу: Київ Соборнна 15-А"))
        .await
        .unwrap();
    assert!(reply.address.is_none());
    let options = reply.choices.unwrap().options;
    assert_eq!(options.len(), 2);
    assert!(options
        .iter()
        .all(|o| o.address.is_none() && o.label.contains("15А")));
    let chosen = client
        .reply_with_address(&opts, question(options[1].follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(chosen.address.unwrap().street, "просп. Соборний");
    assert!(chosen.text.contains(CHOOSE_CHAT));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn private_location_is_a_hint_and_explicit_city_wins() {
    let (openai,power)=clarification_servers(Arc::new(|name,args,seq|{
        assert_eq!(name,"search_addresses");
        let id=if seq==0 {"dtek-kyiv-oblast"} else {"dtek-kyiv"};
        assert_eq!(args["source_id"],id);
        if seq==0 { assert_eq!(args["settlement"],"м. Бровари"); }
        let city=if seq==0 {"м. Бровари"} else {""};
        assert!(args["query"].as_str().unwrap().contains("17"));
        json!({"structuredContent":{"lookup_status":"found","ambiguous":false,"has_more":false,"matches":[{
            "match_kind":"exact_normalized","source_id":id,"settlement":city,"street":"вул. Миру","building":"17"
        }]}})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let hint = AssistantAddressCandidate {
        source_id: "dtek-kyiv-oblast".into(),
        settlement: "м. Бровари".into(),
        street: "вул. Миру".into(),
        building: "99".into(),
    };
    for (query, city) in [
        ("Додай адресу Миру 17", "м. Бровари"),
        ("Додай адресу Київ Миру 17", ""),
    ] {
        let reply = client
            .reply_with_address(
                &opts,
                question(query).with_address_hints(vec![hint.clone()]),
            )
            .await
            .unwrap();
        let verified = reply.address.unwrap();
        assert_eq!(verified.settlement, city);
        assert_eq!(verified.building, "17");
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn same_street_in_two_saved_towns_requires_a_choice_before_searching() {
    let (openai,power)=clarification_servers(Arc::new(|name,args,_|{
        assert_eq!(name,"search_addresses");
        assert_eq!(args["source_id"],"dtek-kyiv-oblast");
        let query=args["query"].as_str().unwrap();
        assert!(query.contains("Ірпінь") && query.contains("17А"));
        json!({"structuredContent":{"lookup_status":"found","ambiguous":false,"has_more":false,"matches":[{
            "match_kind":"exact_normalized","source_id":"dtek-kyiv-oblast","settlement":"м. Ірпінь","street":"вул. Миру","building":"17А"
        }]}})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let hints = ["м. Бровари", "м. Ірпінь"]
        .into_iter()
        .map(|town| AssistantAddressCandidate {
            source_id: "dtek-kyiv-oblast".into(),
            settlement: town.into(),
            street: "вул. Миру".into(),
            building: "99".into(),
        })
        .collect();
    let reply = client
        .reply_with_address(
            &opts,
            question("Додай адресу Миру 17А").with_address_hints(hints),
        )
        .await
        .unwrap();
    assert!(reply.address.is_none() && !reply.text.contains("99"));
    let options = reply.choices.unwrap().options;
    assert_eq!(options.len(), 2);
    let chosen = client
        .reply_with_address(&opts, question(options[1].follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert!(chosen.text.contains(CHOOSE_CHAT));
    assert_eq!(chosen.address.unwrap().settlement, "м. Ірпінь");
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn unscoped_read_limit_offers_regions_without_repeating_the_failed_query() {
    let (openai,power)=clarification_servers(Arc::new(|name,args,seq|{
        assert_eq!(name,"search_addresses");
        assert_eq!(args["query"],"Миру 5");
        if seq==0 {
            assert!(args["source_id"].is_null());
            return json!({"isError":true,"structuredContent":{"lookup_status":"unavailable","reason":"read_limit"}});
        }
        assert_eq!(args["source_id"],"dtek-kyiv");
        json!({"structuredContent":{"lookup_status":"found","ambiguous":false,"has_more":false,"matches":[{
            "match_kind":"exact_normalized","source_id":"dtek-kyiv","settlement":"","street":"вул. Миру","building":"5"
        }]}})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let reply = client
        .reply_with_address(&opts, question("Додай адресу Миру 5"))
        .await
        .unwrap();
    assert!(reply.address.is_none());
    let options = reply.choices.unwrap().options;
    let reply = client
        .reply_with_address(&opts, question(options[0].follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(reply.address.unwrap().building, "5");
    assert!(reply.text.contains(CHOOSE_CHAT));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn locative_address_across_catalogues_checks_house_before_asking_city() {
    struct Numbers(bool);
    impl StreetWarmer for Numbers {
        fn house_numbers<'a>(
            &'a self,
            addr: &'a AssistantAddressCandidate,
            prefix: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<Option<Vec<String>>, AssistantError>> {
            assert_eq!(prefix, "13");
            let second = self.0 && addr.settlement == "с. Вишеньки";
            Box::pin(async move {
                Ok(Some(if second {
                    vec!["13-Б".into()]
                } else {
                    vec!["13".into(), "13/В".into()]
                }))
            })
        }
        fn warm_street<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<bool, AssistantError>> {
            panic!("no watch for lookup")
        }
    }
    let (openai,power)=clarification_servers(Arc::new(|name,args,_|{
        if name=="address_preview"{
            assert_eq!(args["building"],"13/Б");
            return sample_address_preview_result("dtek-kyiv","","вул. Вишняківська","13/Б","GPV40.1","2026-12-12",&[15]);
        }
        assert_eq!(name,"search_addresses");
        if args["query"] == "вишенькиївська 13-Б" {
            let matches=if args["source_id"]=="dtek-kyiv" {
                ["13/Б","13/В"].map(|b|json!({"source_id":"dtek-kyiv","settlement":"","street":"вул. Вишняківська","building":b,"match_kind":"suggestion"})).to_vec()
            } else {vec![]};
            return json!({"structuredContent":{"lookup_status":"needs_selection","matches":matches,"has_more":false}});
        }
        assert_eq!(args["query"],"вишняківська 13б");
        let mut preview=sample_address_preview_result("dtek-kyiv","","вул. Вишняківська","13/Б","GPV4.1","2026-12-12",&[15]);
        preview["structuredContent"]["state"]["address"]=json!({"source_id":"dtek-kyiv","settlement":"","street":"вул. Вишняківська","building":"13/Б"});
        let data=match args["source_id"].as_str().unwrap(){
            "dtek-kyiv"=>json!({"lookup_status":"found","matches":[{"source_id":"dtek-kyiv","street":"вул. Вишняківська","building":"13/Б","settlement":"","match_kind":"exact_normalized","preview":{"state":preview["structuredContent"]["state"]}}],"has_more":false,"ambiguous":false}),
            "dtek-kyiv-oblast"=>json!({"lookup_status":"needs_selection","matches":[],"catalog_streets":(["с. Вишеньки","с. Мотовилівка"].map(|town|json!({"source_id":"dtek-kyiv-oblast","settlement":town,"street":"вул. Вишняківська","match_kind":"exact_street","requested_building":"13б"}))),"has_more":false}),
            _=>json!({"lookup_status":"needs_selection","matches":[],"catalog_streets":[{"match_kind":"suggested_street","street":"Кишинівська"}],"has_more":true})
        };
        json!({"structuredContent":data})
    })).await;
    let mut opts = test_options(&openai, &power);
    opts.open_ai_assistant_max_tool_calls = 12;
    let input = super::voice::normalize("Через хіки вимкнуть слітло на вишень київській 13-Б.");
    let request = question(&input).with_street_warmer(Some(Arc::new(Numbers(false))));
    let client = clarification_client();
    let reply = client.reply_with_address(&opts, request).await.unwrap();
    assert!(
        reply.address.is_none(),
        "fuzzy street requires confirmation"
    );
    let options = reply.choices.unwrap().options;
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].address.as_ref().unwrap().building, "13/Б");
    let selected = client
        .reply_with_address(
            &opts,
            question(&options[0].label).with_chosen_address(options[0].address.clone()),
        )
        .await
        .unwrap();
    assert_eq!(selected.address, options[0].address);
    assert!(
        selected.text.contains("40.1") && selected.text.contains("14:00"),
        "{}",
        selected.text
    );
    for ambiguous in [false, true] {
        let client = clarification_client();
        let request = question("коли включать світло на вишняківській 13б?")
            .with_street_warmer(Some(Arc::new(Numbers(ambiguous))));
        let reply = client.reply_with_address(&opts, request).await.unwrap();
        if ambiguous {
            assert_eq!(reply.choices.unwrap().options.len(), 2);
        } else {
            assert_eq!(reply.address.unwrap().building, "13/Б");
            assert!(reply.choices.is_none());
            assert!(reply.text.contains("14:00"), "{}", reply.text);
        }
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn spoken_kyiv_groups_require_published_hours_and_keep_setup_intent() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        assert_eq!(args["source_id"], "dtek-kyiv");
        let Some(group) = args["group"].as_str() else {
            return json!({"structuredContent":{"source_id":"dtek-kyiv","available_groups":[
                "GPV4.1","GPV41.1","GPV41.2","GPV22.1","GPV22.2","GPV3.1","GPV3.2"
            ]}});
        };
        let mut result =
            sample_group_schedule_result("dtek-kyiv", &format!("GPV{group}"), "2026-12-12", &[8]);
        if matches!(group, "41.2" | "22.2") {
            result["structuredContent"]["days"][0]["groups"] = json!({});
        }
        result
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    let q = voice::normalize("А який графік сьогодні в групі 41 по Києву?");
    let reply = client
        .reply_with_address(&opts, question(&q))
        .await
        .unwrap();
    assert_eq!(reply.group.unwrap().group, "GPV41.1");
    assert!(
        reply.text.contains("07:00") && !reply.text.contains(CHOOSE_CHAT),
        "{}",
        reply.text
    );
    let q = voice::normalize("А додай хрупу 22, поки його мені.");
    let reply = client
        .reply_with_address(&opts, question(&q))
        .await
        .unwrap();
    assert_eq!(reply.group.unwrap().group, "GPV22.1");
    assert!(reply.text.contains(CHOOSE_CHAT));
    let reply = client
        .reply_with_address(&opts, question("Додай групу 3 у Києві"))
        .await
        .unwrap();
    assert!(reply.group.is_none());
    let choices = reply.choices.unwrap().options;
    assert_eq!(choices.len(), 2);
    let chosen = client
        .reply_with_address(&opts, question(choices[1].follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(chosen.group.unwrap().group, "GPV3.2");
    assert!(chosen.text.contains(CHOOSE_CHAT));
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[test]
fn voice_group_spelling_does_not_confuse_city_region_house_or_decimals() {
    assert_eq!(
        AssistantRequestedDay::city_group("група 41 у Київській області"),
        Some(("dtek-kyiv-oblast", "41".into()))
    );
    assert_eq!(
        AssistantRequestedDay::city_group("група 2 в Дніпрі"),
        Some(("dtek-dnipro", "2".into()))
    );
    for q in [
        "Київ вул. Миру 22",
        "групи 41 і 22 по Києву",
        "група 41 у Києві чи Одесі",
    ] {
        assert!(AssistantRequestedDay::city_group(q).is_none(), "{q}");
    }
    assert_eq!(
        voice::normalize("А додай хрупу 22, поки його мені."),
        "А додай групу 22 у Києві мені"
    );
    assert_eq!(
        voice::normalize("додай групу 2,2 по Києву"),
        "додай групу 2.2 у Києві"
    );
    assert_eq!(
        voice::normalize("Поки його немає, не додавай."),
        "Поки його немає, не додавай."
    );
}

#[tokio::test]
async fn spoken_requests_switch_cities_and_only_use_published_subgroups() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "get_schedule");
        let source = args["source_id"].as_str().unwrap();
        let Some(group) = args["group"].as_str() else {
            return json!({"structuredContent":{"source_id":source,"available_groups":[
                "GPV59.1","GPV59.2","GPV3.1","GPV3.2","GPV12.1","GPV12.2","GPV2.1","GPV2.2"
            ]}});
        };
        let mut r =
            sample_group_schedule_result(source, &format!("GPV{group}"), "2026-12-12", &[8]);
        if group.ends_with(".2") && group != "2.2" {
            r["structuredContent"]["days"][0]["groups"] = json!({});
        }
        r
    }))
    .await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (q, source, group) in [
        (
            "Знайди 59 групу по Києві, покажи, коли сьогодні буде відключення, якщо буде.",
            "dtek-kyiv",
            "GPV59.1",
        ),
        (
            "Графік по Дніпру. Ммм, яка? Третя група.",
            "dtek-dnipro",
            "GPV3.1",
        ),
        (
            "Слухай, покажи мені графік. 12 група, Дніпро.",
            "dtek-dnipro",
            "GPV12.1",
        ),
        (
            "Кривий Рок, 2-я вулиця. Генерала Миру. Третя група.",
            "dtek-dnipro",
            "GPV3.1",
        ),
        (
            "Покажи п’ятдесят дев’яту чергу в Києві",
            "dtek-kyiv",
            "GPV59.1",
        ),
        ("Дніпро, три крапка один група", "dtek-dnipro", "GPV3.1"),
    ] {
        let q = voice::normalize(q);
        assert!(!AssistantReplyEvidence::is_unrelated_task(&q));
        let r = client
            .reply_with_address(&opts, question(&q))
            .await
            .unwrap();
        let g = r.group.unwrap_or_else(|| panic!("{q}: {}", r.text));
        assert_eq!(g.source_id, source, "{q}");
        assert_eq!(g.group, group, "{q}");
        assert!(
            r.text.contains("07:00") && !r.text.contains(CHOOSE_CHAT),
            "{q}: {}",
            r.text
        );
    }
    let r = client
        .reply_with_address(&opts, question("а тепер дванадцята група"))
        .await
        .unwrap();
    assert_eq!(r.group.unwrap().group, "GPV12.1");
    let client = clarification_client();
    let r = client
        .reply_with_address(&opts, question("додай третю групу"))
        .await
        .unwrap();
    let choice = r
        .choices
        .unwrap()
        .options
        .into_iter()
        .find(|c| c.label.contains("Дніпро"))
        .unwrap();
    let r = client
        .reply_with_address(&opts, question(choice.follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(r.group.unwrap().group, "GPV3.1");
    assert!(r.text.contains(CHOOSE_CHAT));
    let r = client
        .reply_with_address(&opts, question("група 2 в Дніпрі"))
        .await
        .unwrap();
    let choices = r.choices.unwrap().options;
    assert_eq!(choices.len(), 2);
    assert!(choices[1].label.contains("Дніпро"));
    let chosen = client
        .reply_with_address(&opts, question(choices[1].follow_up.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(chosen.group.unwrap().group, "GPV2.2");
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn incomplete_voice_corrections_never_overwrite_the_catalogue_street() {
    struct Empty;
    impl StreetWarmer for Empty {
        fn house_numbers<'a>(
            &'a self,
            _: &'a AssistantAddressCandidate,
            _: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<Option<Vec<String>>, AssistantError>> {
            Box::pin(async { Ok(Some(vec!["111".into()])) })
        }
        fn warm_street<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: CancellationToken,
        ) -> BoxFuture<'a, Result<bool, AssistantError>> {
            panic!("read only")
        }
    }
    let (openai,power)=clarification_servers(Arc::new(|name,args,_|{
        assert_eq!(name,"search_addresses");
        let q=args["query"].as_str().unwrap();
        assert!(q.contains("Миру"),"{q}");
        let n=if q.ends_with("13"){"13"}else{assert!(q.ends_with(" 1"),"{q}");"1"};
        json!({"structuredContent":{
            "lookup_status":"not_found","reason":"house_not_in_subscribed_cache","matches":[],"has_more":false,
            "ambiguous":false,"catalog_streets":[{"source_id":"dtek-kyiv","settlement":"","street":"вул. Миру",
                "match_kind":"exact_street","requested_building":n,"houses_cached":false}]}})
    })).await;
    let opts = test_options(&openai, &power);
    let client = clarification_client();
    for (q, msg) in [
        ("Київ, Миру вулиця, 13", "№ 13"),
        ("Ну як це немає? Дом номер один.", "№ 1."),
        ("Будинк.", "номер"),
        ("Одін.", "№ 1."),
    ] {
        let r = client
            .reply_with_address(&opts, question(q).with_street_warmer(Some(Arc::new(Empty))))
            .await
            .unwrap();
        assert!(
            r.text.contains("вул. Миру") && r.text.contains(msg),
            "{q}: {}",
            r.text
        );
        assert!(r.address.is_none());
    }
    assert!(openai.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn chosen_house_label_is_a_request_for_verified_hours_even_without_a_question() {
    let (openai, power) = clarification_servers(Arc::new(|name, args, _| {
        assert_eq!(name, "address_preview");
        // Also simulate the operator returning a different house.
        assert!(matches!(args["building"].as_str(), Some("13/Б" | "13/В")));
        let mut res = sample_address_preview_result(
            "dtek-kyiv",
            "",
            "вул. Вишняківська",
            "13/Б",
            "GPV40.1",
            "2026-12-12",
            &[22, 23, 24],
        );
        let d = &mut res["structuredContent"];
        d["address_label"] = json!("вул. Вишняківська, буд. 13/Б");
        d["state"]["address"] = args.clone();
        d["state"]["lines"][0]["schedule"]["days"][0]["hours"]["21"] = json!("second");
        res
    }))
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(MockOpenAiResponder::new(Arc::new(|_, _| {
            openai_text("Зараз світло точно є!")
        })))
        .mount(&openai)
        .await;
    let opts = test_options(&openai, &power);
    let chosen = AssistantAddressCandidate {
        source_id: "dtek-kyiv".into(),
        settlement: String::new(),
        street: "вул. Вишняківська".into(),
        building: "13/Б".into(),
    };
    for q in [
        "вул. Вишняківська, буд. 13/Б",
        "Коли вимкнуть світло?",
        "Графік за цією адресою",
        "Додай адресу",
    ] {
        let r = clarification_client()
            .reply_with_address(&opts, question(q).with_chosen_address(Some(chosen.clone())))
            .await
            .unwrap();
        assert_eq!(r.address.as_ref(), Some(&chosen));
        if q == "Додай адресу" {
            assert!(r.text.contains(CHOOSE_CHAT), "{}", r.text);
        } else {
            assert!(
                r.text.contains("13/Б")
                    && r.text.contains("40.1")
                    && r.text.contains("20:30")
                    && !r.text.contains(CHOOSE_CHAT),
                "{q}: {}",
                r.text
            );
        }
    }
    let mut wrong = chosen;
    wrong.building = "13/В".into();
    let r = clarification_client()
        .reply_with_address(
            &opts,
            question("буд. 13/В").with_chosen_address(Some(wrong)),
        )
        .await
        .unwrap();
    assert!(r.address.is_none() && !r.text.contains("40.1") && !r.clear_previous_actions);
    assert!(openai.received_requests().await.unwrap().is_empty());
}
