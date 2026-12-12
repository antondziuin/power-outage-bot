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
                            "source_id": "dtek-krem",
                            "source_label": "Київська область",
                            "settlement": "м. Бровари",
                            "street": "вул. Київська",
                            "building": "10",
                            "address_label": "м. Бровари, вул. Київська, 10"
                        },
                        {
                            "match_kind": "suggestion",
                            "source_id": "dtek-krem",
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
                sample_group_schedule_result("dtek-krem", &canonical, "2026-04-20", &[10, 11])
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
            "c_sug",
            "search_addresses",
            json!({ "query": "Бровари Київська 10" }),
        ),
        1 => openai_text("Оберіть потрібний будинок."),
        2 => openai_tool_call(
            "c_g1",
            "get_schedule",
            json!({ "source_id": "dtek-krem", "group": "4.1" }),
        ),
        3 => openai_tool_call(
            "c_g2",
            "get_schedule",
            json!({ "source_id": "dtek-krem", "group": "5.2" }),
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
                sample_group_schedule_result("dtek-krem", "GPV4.1", "2026-04-20", &[11, 12])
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
            json!({ "source_id": "dtek-krem", "group": "4.1" }),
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
        openai_text("Ймовірно, для м. Київ, вул. Хрещатик, 1 це Черга 5.2 (dtek-kem).")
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
                            "source_id": "dtek-krem",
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
                                "source_id": "dtek-krem",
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
                                "source_id": "dtek-krem",
                                "settlement": "м. Бровари",
                                "street": "вул. Нова",
                                "building": "5"
                            }]
                        }
                    })
                }
            }
            "address_preview" => sample_address_preview_result(
                "dtek-krem",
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
            assert_eq!(source_id, "dtek-krem");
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
            json!({ "source_id": "dtek-krem" }),
        ),
        1 => openai_text("У Київській області 1234 будинків."),
        2 => openai_tool_call(
            "c_search",
            "search_addresses",
            json!({ "source_id": "dtek-krem", "settlement": "м. Бровари", "street": "вул. Нова", "building": "5" }),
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
            source_id: "dtek-krem".to_owned(),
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

    let oa = MockOpenAiResponder::new(Arc::new(|req, seq| {
        if seq == 0 {
            assert!(req["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("requested_group"));
            openai_tool_call(
                "kyiv",
                "get_schedule",
                json!({"source_id":"dtek-kyiv","group":"9.1"}),
            )
        } else {
            openai_text("Графік групи 9.1")
        }
    }));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(oa)
        .mount(&openai)
        .await;
    let selected = client
        .reply_with_address(&opts, question(follow_up))
        .await
        .unwrap();
    assert_eq!(selected.group.unwrap().source_id, "dtek-kyiv");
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
