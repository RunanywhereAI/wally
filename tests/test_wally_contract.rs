//! Port of tests/test_wally_contract.cpp. The generated console binding is in
//! lockstep with its pinned contract, and it round-trips the shapes the CLI
//! actually sends and receives.

use wally::account::console_contract as contract;

// contracts/wally-cli-v1.openapi.json, relative to this crate's root. The C++
// test located this at compile time via a CMake define; `include_bytes!` gets
// the same effect without one.
const CONTRACT_BYTES: &[u8] = include_bytes!("../contracts/wally-cli-v1.openapi.json");
const DECISIONS_CONTRACT_BYTES: &[u8] =
    include_bytes!("../contracts/wally-decisions-public-v1.openapi.json");

#[test]
fn decisions_cli_metadata_matches_pinned_header_schema() {
    use wally::account::decisions_output::{
        RequestId, ResponseMetadata, REQUEST_ID_MAX_CHARS, REQUEST_ID_MIN_CHARS,
    };
    let contract: serde_json::Value = serde_json::from_slice(DECISIONS_CONTRACT_BYTES).unwrap();
    let schema = &contract["components"]["schemas"]["RequestId"];
    assert_eq!(schema["type"], "string");
    assert_eq!(schema["minLength"], REQUEST_ID_MIN_CHARS);
    assert_eq!(schema["maxLength"], REQUEST_ID_MAX_CHARS);
    assert!(
        schema.get("pattern").is_none(),
        "update adapter when ID constraints change"
    );
    let header = &contract["components"]["responses"]["Error"]["headers"]["x-request-id"];
    assert_eq!(header["schema"]["$ref"], "#/components/schemas/RequestId");
    assert!(RequestId::parse("").is_none());
    assert!(RequestId::parse(&"x".repeat(257)).is_none());
    assert!(RequestId::parse("unsafe\nheader").is_none());
    let id = "x".repeat(256);
    assert_eq!(RequestId::parse(&id).unwrap().as_str(), id);
    let body = wally::account::decisions_contract::DecisionsResponse::default();
    let mut enriched = ResponseMetadata::default().success_json(&body);
    assert_eq!(enriched.get("http_status"), Some(&serde_json::Value::Null));
    assert_eq!(enriched.get("request_id"), Some(&serde_json::Value::Null));
    let fields = enriched.as_object_mut().unwrap();
    fields.remove("request_id");
    fields.remove("http_status");
    assert_eq!(enriched, body.to_json());
}

#[test]
fn binding_matches_the_pinned_contract() {
    // The header's pin must equal the SHA-256 of the artifact on disk. If they
    // differ, someone edited one without regenerating the other.
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(CONTRACT_BYTES));
    assert_eq!(
        digest,
        contract::CONTRACT_SHA256,
        "contract hash drifted from the generated binding"
    );
}

#[test]
fn bindings_match_the_legacy_contracts_they_merge() {
    // Released CLIs talk to legacy production until the DNS flip, so each
    // binding also reads what only legacy sends. The legacy pin is checked
    // the same way as the contract pin: a hash in the header of the file
    // generated from it.
    use sha2::{Digest, Sha256};
    use wally::account::decisions_contract;
    const LEGACY: &[u8] = include_bytes!("../contracts/wally-cli-v1.legacy.openapi.json");
    const DECISIONS_LEGACY: &[u8] =
        include_bytes!("../contracts/wally-decisions-public-v1.legacy.openapi.json");
    assert_eq!(
        hex::encode(Sha256::digest(LEGACY)),
        contract::LEGACY_CONTRACT_SHA256,
        "legacy contract hash drifted from the generated binding"
    );
    assert_eq!(
        hex::encode(Sha256::digest(DECISIONS_LEGACY)),
        decisions_contract::LEGACY_CONTRACT_SHA256,
        "legacy decisions contract hash drifted from the generated binding"
    );
}

#[test]
fn decisions_binding_matches_the_pinned_contract() {
    use sha2::{Digest, Sha256};
    use wally::account::decisions_contract;
    let digest = hex::encode(Sha256::digest(DECISIONS_CONTRACT_BYTES));
    assert_eq!(digest, decisions_contract::CONTRACT_SHA256);

    let versions = include_str!("../versions.toml");
    assert!(
        versions.contains(&format!("decisions_contract_sha256 = \"{digest}\"")),
        "versions.toml decisions contract pin drifted"
    );
    // The source commit lives in versions.toml alone; here it only has to be
    // a full commit id, so a re-vendor touches one pin, not two.
    let commit = versions
        .lines()
        .find_map(|line| line.strip_prefix("decisions_source_commit = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("versions.toml names the decisions source commit");
    assert_eq!(
        commit.len(),
        40,
        "decisions_source_commit is a full commit id"
    );
    assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn decisions_response_reads_the_served_prompt_format_as_an_integer() {
    // The decision model serves prompt format 3, an integer on the wire. The
    // contract spells it as an untyped `enum: [2, 3]`, which the generator
    // once carried as a string, failing every response.
    use wally::account::decisions_contract as decision;
    let response = serde_json::json!({
        "object": "decisions", "model": "eve", "prompt_format_version": 3,
        "answers": {
            "owner": {"type": "choice", "probabilities": {"billing": 0.989, "auth": 0.011},
                      "label_mass": 1.0, "choice": "billing"},
            "severity": {"type": "score", "probabilities": {"0": 0.1, "1": 0.2, "2": 0.7},
                         "label_mass": 1.0, "score": 1.6}
        },
        "usage": {"prompt_tokens": 214, "completion_tokens": 0, "total_tokens": 214}
    });
    let parsed = decision::DecisionsResponse::from_json(&response).expect("typed response");
    assert_eq!(parsed.prompt_format_version, 3);
    assert_eq!(parsed.answers.0["owner"].choice.as_deref(), Some("billing"));
    assert_eq!(parsed.answers.0["severity"].score, Some(1.6));
    assert_eq!(parsed.to_json(), response);
}

#[test]
fn decisions_contract_round_trips_typed_questions_and_answers() {
    use wally::account::decisions_contract as decision;
    let request = serde_json::json!({
        "model": "eve",
        "input": "The checkout is blank",
        "questions": [
            {"id": "bug", "type": "yes_no", "question": "Is this a bug?"},
            {"id": "owner", "type": "choice", "question": "Who owns it?",
             "options": [{"name": "frontend"}, {"name": "payments"}]}
        ],
        "temperature": 1.0
    });
    let parsed = decision::DecisionsRequest::from_json(&request).expect("typed request");
    assert_eq!(parsed.questions.len(), 2);
    assert_eq!(parsed.to_json(), request);

    let response = serde_json::json!({
        "object": "decisions", "model": "eve", "prompt_format_version": 3,
        "answers": {
            "bug": {"type": "yes_no", "probabilities": {"yes": 0.9, "no": 0.1}, "label_mass": 0.8}
        },
        "usage": {"prompt_tokens": 42, "completion_tokens": 0, "total_tokens": 42}
    });
    let parsed = decision::DecisionsResponse::from_json(&response).expect("typed response");
    assert_eq!(parsed.answers.0["bug"].probabilities.0["yes"], 0.9);
}

#[test]
fn request_and_response_round_trip() {
    // A request serializes to exactly the fields the server expects.
    let start = contract::CliStartRequest {
        client: contract::CliClient::KRcli,
        hostname: "Homes-MacBook-Pro.local".to_string(),
    };
    let start_json = start.to_json();
    let object = start_json.as_object().expect("object");
    assert_eq!(object.get("client").and_then(|v| v.as_str()), Some("rcli"));
    assert_eq!(
        object.get("hostname").and_then(|v| v.as_str()),
        Some(start.hostname.as_str())
    );
    assert_eq!(
        object.len(),
        2,
        "CliStartRequest did not serialize to the contract shape"
    );

    // A response with a nullable field absent leaves the optional empty; present
    // fills it. PollResponse is the one with optionals.
    let pending = serde_json::json!({"status": "pending"});
    let poll_pending = contract::PollResponse::from_json(&pending).expect("parses");
    assert_eq!(poll_pending.status, contract::PollStatus::KPending);
    assert!(
        poll_pending.access_token.is_none(),
        "PollResponse mis-parsed the pending case"
    );

    let approved = serde_json::json!({
        "status": "approved",
        "access_token": "sk-x",
        "email": "a@b.co",
        "expires_in": 3600,
        "plan": "beta",
        "refresh_token": "r-x",
    });
    let poll_approved = contract::PollResponse::from_json(&approved).expect("parses");
    assert_eq!(poll_approved.status, contract::PollStatus::KApproved);
    assert_eq!(poll_approved.access_token.as_deref(), Some("sk-x"));
    assert_eq!(poll_approved.plan, Some(contract::CliPlan::KBeta));

    // A plan this build has never heard of still signs the person in.
    let mut newer_plan = approved.clone();
    newer_plan["plan"] = serde_json::json!("a-plan-from-next-year");
    let poll_newer = contract::PollResponse::from_json(&newer_plan).expect("unknown plan parses");
    assert_eq!(poll_newer.plan, Some(contract::CliPlan::KBeta));
    assert_eq!(poll_newer.access_token.as_deref(), Some("sk-x"));

    // Any other unknown enum value is a hard parse error, never a silent default.
    let unknown = serde_json::json!({"status": "banana"});
    assert!(
        contract::PollResponse::from_json(&unknown).is_err(),
        "an unknown PollStatus should have errored"
    );

    // A nested response with arrays parses end to end.
    let usage = serde_json::json!({
        "credit": {"balance_micros": 1985000, "granted_micros": 2000000, "spent_micros": 15000},
        "totals": {"requests": 3, "prompt_tokens": 10, "completion_tokens": 5, "cached_tokens": 0, "cost_micros": 16},
        "windows": [{"window": "1h", "seconds": 3600, "totals": {"requests": 0, "prompt_tokens": 0, "completion_tokens": 0, "cached_tokens": 0, "cost_micros": 0}}],
        "timeline": [],
        "models": [],
        "recent": [],
    });
    let parsed = contract::CliUsageResponse::from_json(&usage).expect("parses");
    assert_eq!(parsed.credit.balance_micros, 1985000);
    assert_eq!(parsed.windows.len(), 1);
    assert_eq!(parsed.windows[0].window, contract::CliUsageWindowLabel::K1h);
}

// A settled-request page parses end to end and survives a serialize-and-reparse:
// every field the contract names, the nullable shapes (present and null) and the
// required ones.
#[test]
fn usage_request_page_round_trip() {
    let page = serde_json::json!({
        "as_of": "2026-09-25T08:34:18.548805Z",
        "totals": {
            "requests": 2, "prompt_tokens": 1000, "cached_tokens": 900,
            "noncached_prompt_tokens": 100, "completion_tokens": 50,
            "reasoning_tokens": 20, "cost_micros": 12345
        },
        "requests": [
            {
                "request_id": "ledger-1", "response_request_id": "resp-1",
                "api_key_id": null, "model": "glm-5.3-flash",
                "provider": "self_hosted_sglang", "status_code": 200,
                "error_code": null, "finish_reason": "stop", "stream": true,
                "ts_start": "2026-09-25T08:00:00Z", "ts_end": "2026-09-25T08:00:01Z",
                "recorded_at": "2026-09-25T08:00:02Z", "prompt_tokens": 800,
                "cached_tokens": 700, "noncached_prompt_tokens": 100,
                "completion_tokens": 40, "reasoning_tokens": 20,
                "max_tokens_requested": 4096, "max_tokens_granted": 2048,
                "ttft_ms": 310, "tpot_ms": null, "cost_micros": 12345,
                "pricing_version": "2026-09-23.1"
            },
            // Every nullable at null: the read must leave them absent.
            {
                "request_id": "ledger-2", "response_request_id": null,
                "api_key_id": null, "model": "gemma-4", "provider": "vertex_ai",
                "status_code": 500, "error_code": "upstream_error",
                "finish_reason": null, "stream": false,
                "ts_start": "2026-09-25T07:00:00Z", "ts_end": null,
                "recorded_at": "2026-09-25T07:00:01Z", "prompt_tokens": 200,
                "cached_tokens": 200, "noncached_prompt_tokens": 0,
                "completion_tokens": 10, "reasoning_tokens": 0,
                "max_tokens_requested": null, "max_tokens_granted": null,
                "ttft_ms": null, "tpot_ms": null, "cost_micros": 0,
                "pricing_version": "2026-09-23.1"
            }
        ],
        "next_cursor": "eyJuZXh0IjoxfQ",
    });
    let parsed =
        contract::UsageRequestPage::from_json(&page).expect("a contract-shaped page parses");
    assert_eq!(parsed.as_of, "2026-09-25T08:34:18.548805Z");
    assert_eq!(parsed.totals.requests, 2);
    assert_eq!(parsed.totals.cost_micros, 12345);
    assert_eq!(parsed.next_cursor.as_deref(), Some("eyJuZXh0IjoxfQ"));

    assert_eq!(parsed.requests.len(), 2);
    let first = &parsed.requests[0];
    assert_eq!(first.response_request_id.as_deref(), Some("resp-1"));
    assert_eq!(
        first.provider,
        Some(contract::UsageProvider::KSelfHostedSglang)
    );
    assert_eq!(first.request_id, "ledger-1");
    assert_eq!(first.api_key_id, None);
    assert_eq!(first.model, "glm-5.3-flash");
    assert_eq!(first.status_code, 200);
    assert_eq!(first.error_code, None);
    assert_eq!(first.finish_reason.as_deref(), Some("stop"));
    assert!(first.stream);
    assert_eq!(first.ts_start, "2026-09-25T08:00:00Z");
    assert_eq!(first.ts_end.as_deref(), Some("2026-09-25T08:00:01Z"));
    assert_eq!(first.recorded_at, "2026-09-25T08:00:02Z");
    assert_eq!(
        (
            first.prompt_tokens,
            first.cached_tokens,
            first.noncached_prompt_tokens,
            first.completion_tokens,
            first.reasoning_tokens,
        ),
        (800, 700, 100, 40, 20)
    );
    assert_eq!(first.max_tokens_requested, Some(4096));
    assert_eq!(first.max_tokens_granted, Some(2048));
    assert_eq!(first.ttft_ms, Some(310));
    assert_eq!(first.tpot_ms, None);
    assert_eq!(first.cost_micros, 12345);
    assert_eq!(first.pricing_version, "2026-09-23.1");

    let second = &parsed.requests[1];
    assert!(
        second.response_request_id.is_none()
            && second.ts_end.is_none()
            && second.ttft_ms.is_none()
            && second.max_tokens_granted.is_none()
            && second.max_tokens_requested.is_none()
            && second.finish_reason.is_none()
            && second.tpot_ms.is_none(),
        "a null must read as absent, not as a default value"
    );
    assert_eq!(second.provider, Some(contract::UsageProvider::KVertexAi));
    assert_eq!(second.status_code, 500);
    assert_eq!(second.error_code.as_deref(), Some("upstream_error"));
    assert!(!second.stream);

    let totals = &parsed.totals;
    assert_eq!(
        (
            totals.prompt_tokens,
            totals.cached_tokens,
            totals.noncached_prompt_tokens,
            totals.completion_tokens,
            totals.reasoning_tokens,
        ),
        (1000, 900, 100, 50, 20)
    );

    // Serialized and read back, the page is the same page.
    let reparsed = contract::UsageRequestPage::from_json(&parsed.to_json())
        .expect("the binding reads what it writes");
    assert_eq!(reparsed, parsed);

    // A body that omits members still parses, so the CLI survives a server that
    // lags the contract. A body that is not an object at all does not.
    let sparse = serde_json::json!({"as_of": "2026-09-25T08:00:00Z", "totals": {}, "requests": [], "next_cursor": null});
    let quiet = contract::UsageRequestPage::from_json(&sparse).expect("a sparse page parses");
    assert_eq!(quiet.totals.requests, 0);
    assert!(quiet.requests.is_empty() && quiet.next_cursor.is_none());
    assert!(contract::UsageRequestPage::from_json(&serde_json::json!([])).is_err());
}

// The export's query bounds are checked by hand in `usage_requests.rs`, before
// anything is sent. This pins every one of them to the artifact, so a contract
// that moves a bound fails here instead of the CLI refusing (or sending) the
// wrong thing.
#[test]
fn usage_request_query_bounds_match_the_contract() {
    use wally::account;

    let artifact: serde_json::Value =
        serde_json::from_slice(CONTRACT_BYTES).expect("the contract is JSON");
    let schemas = &artifact["components"]["schemas"];
    let parameter = |name: &str| {
        let value = &schemas[format!("ListCliUsageRequestsQuery{name}Value")];
        // Optional filters are `anyOf: [{...}, {"type": "null"}]`.
        value["anyOf"]
            .as_array()
            .and_then(|options| options.iter().find(|o| o["type"] != "null"))
            .unwrap_or(value)
            .clone()
    };

    let model = parameter("Model");
    assert_eq!(model["pattern"], account::MODEL_ID_PATTERN);
    assert_eq!(model["minLength"], 1);
    assert_eq!(model["maxLength"], account::USAGE_REQUESTS_ID_MAX_CHARS);

    let response_request_id = parameter("ResponseRequestId");
    assert_eq!(response_request_id["minLength"], 1);
    assert_eq!(
        response_request_id["maxLength"],
        account::USAGE_REQUESTS_ID_MAX_CHARS
    );

    let status = parameter("StatusCode");
    assert_eq!(status["minimum"], account::HTTP_STATUS_MIN);
    assert_eq!(status["maximum"], account::HTTP_STATUS_MAX);

    let limit = parameter("Limit");
    assert_eq!(limit["minimum"], 1);
    assert_eq!(limit["maximum"], account::USAGE_REQUESTS_MAX_LIMIT);
    assert_eq!(limit["default"], account::USAGE_REQUESTS_DEFAULT_LIMIT);

    let cursor = parameter("Cursor");
    assert_eq!(cursor["minLength"], 1);
    assert_eq!(
        cursor["maxLength"],
        account::USAGE_REQUESTS_CURSOR_MAX_CHARS
    );

    // The hand-written check agrees with the pattern it stands in for.
    for accepted in ["glm-5.3", "org/glm-5.3:fp8_v1", "A", "9b"] {
        assert!(account::model_id_is_valid(accepted), "{accepted}");
    }
    for refused in ["", "-glm", ".x", "/x", "glm 5", "glm&x", "glm\u{e9}", "a?b"] {
        assert!(!account::model_id_is_valid(refused), "{refused:?}");
    }
    assert!(account::model_id_is_valid(&"m".repeat(128)));
    assert!(!account::model_id_is_valid(&"m".repeat(129)));
}

// AGENTS.md's P0 rule: a direct HTTP call is either a generated binding or a
// *mechanically verified* thin adapter. console.rs hand-builds every URL with
// `format!`, so this drives the real request builder for all ten operations
// through a capturing transport and checks each one against the artifact
// itself -- not against a second hand-written list of what the URLs "should"
// be, which could drift the same way the requests could. A renamed query
// parameter, a moved path, or an operation the artifact no longer has all
// fail here instead of as a 404/422 on somebody's terminal.
#[test]
fn every_console_request_matches_the_pinned_contract() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use wally::account::{
        Authorization, ConsoleClient, HttpRequest, HttpResponse, Transport, UsageQuery,
        UsageRequestsQuery,
    };

    let artifact: serde_json::Value =
        serde_json::from_slice(CONTRACT_BYTES).expect("the contract is JSON");

    // The template (e.g. "/v1/requests/{request_id}/cancel") and operation
    // object whose path matches `path` segment-for-segment, a `{...}` segment
    // standing in for anything, and whose method matches. `None` is the
    // "operation missing from the contract" case.
    fn find_operation<'a>(
        artifact: &'a serde_json::Value,
        method: &str,
        path: &str,
    ) -> Option<&'a serde_json::Value> {
        let paths = artifact.get("paths")?.as_object()?;
        let wanted: Vec<&str> = path.trim_matches('/').split('/').collect();
        for (template, methods) in paths {
            let candidate: Vec<&str> = template.trim_matches('/').split('/').collect();
            if candidate.len() != wanted.len() {
                continue;
            }
            let matches = candidate
                .iter()
                .zip(wanted.iter())
                .all(|(t, w)| (t.starts_with('{') && t.ends_with('}')) || t == w);
            if matches {
                if let Some(op) = methods.get(method.to_ascii_lowercase().as_str()) {
                    return Some(op);
                }
            }
        }
        None
    }

    // The `query` parameter names an operation names, resolving `$ref`s into
    // `components.parameters` the way every parameter on these routes is
    // written.
    fn query_param_names(
        artifact: &serde_json::Value,
        operation: &serde_json::Value,
    ) -> HashSet<String> {
        let component_params = &artifact["components"]["parameters"];
        operation
            .get("parameters")
            .and_then(|p| p.as_array())
            .into_iter()
            .flatten()
            .filter_map(|param| {
                let resolved = match param.get("$ref").and_then(|r| r.as_str()) {
                    Some(reference) => {
                        let name = reference.rsplit('/').next().unwrap_or_default();
                        component_params.get(name)?
                    }
                    None => param,
                };
                if resolved.get("in").and_then(|v| v.as_str()) == Some("query") {
                    resolved
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                } else {
                    None
                }
            })
            .collect()
    }

    fn query_names_in(query: &str) -> HashSet<String> {
        if query.is_empty() {
            return HashSet::new();
        }
        query
            .split('&')
            .map(|pair| pair.split('=').next().unwrap_or_default().to_string())
            .collect()
    }

    const ORIGIN: &str = "https://console.example.test";

    let requests: Arc<Mutex<Vec<HttpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let transport: Transport = Arc::new(
        move |request: &HttpRequest| -> Result<HttpResponse, String> {
            captured.lock().unwrap().push(request.clone());
            Ok(HttpResponse {
                status: 200,
                body: "{}".to_string(),
                headers: Default::default(),
            })
        },
    );
    let client = ConsoleClient::new(Some(transport));

    // Every operation the CLI calls, driven for real. Return values are not
    // checked here -- the fake transport's body does not satisfy every
    // response contract -- only what was actually asked for.
    let _ = client.begin_authorization(ORIGIN, "test-host", None);
    let authorization = Authorization {
        request_code: "ABCD-EFGH".to_string(),
        poll_secret: "poll-secret".to_string(),
        verification_url: String::new(),
        expires_in: 300,
        interval: 1,
    };
    let _ = client.poll(ORIGIN, &authorization);
    let _ = client.refresh(ORIGIN, "refresh-token");
    let _ = client.who_am_i(ORIGIN, "access-token");
    let _ = client.revoke(ORIGIN, "access-token", "refresh-token");
    let _ = client.fetch_usage(
        ORIGIN,
        "access-token",
        &UsageQuery {
            days: 7,
            model: "glm-5.3-flash".to_string(),
            limit: 20,
        },
    );
    // Every query parameter the CLI's usage-requests query knows how to send.
    let _ = client.fetch_usage_requests(
        ORIGIN,
        "access-token",
        &UsageRequestsQuery {
            since: "2026-09-01T00:00:00Z".to_string(),
            until: "2026-09-02T00:00:00Z".to_string(),
            model: Some("glm-5.3-flash".to_string()),
            status_code: Some(500),
            response_request_id: Some("resp-9".to_string()),
            limit: 25,
            cursor: Some("cursor-token".to_string()),
        },
    );
    let _ = client.fetch_models(ORIGIN, "access-token");
    let _ = client.fetch_catalog(ORIGIN, "access-token");
    let _ = client.cancel_request(ORIGIN, "access-token", "req-123", 0);

    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        10,
        "expected one request per CLI operation: {requests:#?}"
    );

    for request in requests.iter() {
        let rest = request
            .url
            .strip_prefix(ORIGIN)
            .expect("every console request is rooted at the console origin");
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));

        let operation = find_operation(&artifact, &request.method, path).unwrap_or_else(|| {
            panic!(
                "{} {path} is not an operation the pinned contract defines",
                request.method
            )
        });

        let allowed = query_param_names(&artifact, operation);
        for sent in query_names_in(query) {
            assert!(
                allowed.contains(&sent),
                "{} {path} sent query parameter {sent:?}, which the contract does not name \
                 (contract allows {allowed:?})",
                request.method
            );
        }
    }
}

#[test]
fn public_model_list_and_catalog_parse_new_models_with_updated_contract_fields() {
    // Verbatim /v1/models rows from prod (catalogue generation 94, price version
    // new-infra-2026-12-29.1) for the 6 new public models, exercising the
    // updated contract fields: created, description, hugging_face_id,
    // quantization, supported_features, supported_sampling_parameters,
    // reasoning, datacenters, and pricing.input_cache_read.
    let models_json = serde_json::json!({
        "object": "list",
        "data": [
            {
                "id": "deepseek-v4.1-flash-1214",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "DeepSeek V4.1 Flash 1214",
                "description": "DeepSeek V4.1 Flash, the 2026-12-14 snapshot, with a 1,048,576-token context window. Thinks at high by default; reasoning_effort none turns thinking off.",
                "hugging_face_id": "deepseek-ai/DeepSeek-V4.1-Flash-1214",
                "quantization": "fp8",
                "context_length": 1048576,
                "max_input_tokens": 1048576,
                "max_output_length": 65536,
                "max_output_tokens": 65536,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "reasoning"],
                "supported_sampling_parameters": ["temperature", "top_p", "max_tokens"],
                "pricing": {
                    "prompt": "0.000000375",
                    "completion": "0.0000015",
                    "input_cache_read": "0.000000008"
                },
                "reasoning": {
                    "levels": ["minimal", "low", "medium", "high", "max"],
                    "default_level": "high",
                    "thinking_off": true,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 65536
                },
                "datacenters": [{"country_code": "US"}]
            },
            {
                "id": "deepseek-v4.1-flash-uncensored",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "DeepSeek V4.1 Flash Uncensored",
                "description": "The dealignai uncensored fine-tune of DeepSeek V4.1 Flash 1017, with a 262,144-token context window. Thinks at high by default; reasoning_effort none turns thinking off.",
                "hugging_face_id": "dealignai/DeepSeek-V4.1-Flash-1017-UNCENSORED-FP8",
                "quantization": "fp8",
                "context_length": 262144,
                "max_input_tokens": 262144,
                "max_output_length": 131072,
                "max_output_tokens": 131072,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "reasoning"],
                "supported_sampling_parameters": ["temperature", "top_p", "max_tokens"],
                "pricing": {
                    "prompt": "0.00000023",
                    "completion": "0.0000009",
                    "input_cache_read": "0.0000000225"
                },
                "reasoning": {
                    "levels": ["minimal", "low", "medium", "high", "max"],
                    "default_level": "high",
                    "thinking_off": true,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 131072
                },
                "datacenters": [{"country_code": "US"}]
            },
            {
                "id": "deepseek-v4.1-flash-1017-uncensored",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "DeepSeek V4.1 Flash 1017 Uncensored",
                "description": "The dealignai uncensored fine-tune of DeepSeek V4.1 Flash 1017, with a 262,144-token context window. Thinks at high by default; reasoning_effort none turns thinking off.",
                "hugging_face_id": "dealignai/DeepSeek-V4.1-Flash-1017-UNCENSORED-FP8",
                "quantization": "fp8",
                "context_length": 262144,
                "max_input_tokens": 262144,
                "max_output_length": 131072,
                "max_output_tokens": 131072,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "reasoning"],
                "supported_sampling_parameters": ["temperature", "top_p", "max_tokens"],
                "pricing": {
                    "prompt": "0.00000023",
                    "completion": "0.0000009",
                    "input_cache_read": "0.0000000225"
                },
                "reasoning": {
                    "levels": ["minimal", "low", "medium", "high", "max"],
                    "default_level": "high",
                    "thinking_off": true,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 131072
                },
                "datacenters": [{"country_code": "US"}]
            },
            {
                "id": "ergo-1.0",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "Ergo 1.0",
                "description": "Ergo 1.0, an open-weight agentic model with a 1,000,000-token context window. It always reasons and does not show its reasoning.",
                "hugging_face_id": "Amazon-FMR/Ergo",
                "quantization": "mxfp4",
                "context_length": 1000000,
                "max_input_tokens": 1000000,
                "max_output_length": 65536,
                "max_output_tokens": 65536,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "structured_outputs"],
                "supported_sampling_parameters": ["max_tokens"],
                "pricing": {
                    "prompt": "0.0000011",
                    "completion": "0.0000033",
                    "input_cache_read": "0.000000033"
                },
                "reasoning": {
                    "levels": ["low", "medium", "high"],
                    "default_level": null,
                    "thinking_off": false,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 65536
                },
                "datacenters": [{"country_code": "US"}]
            },
            {
                "id": "kimi-k3.1-pro",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "Kimi K3.1 Pro",
                "description": "Kimi K3.1 Pro with a 1,048,576-token context window. Thinking is on by default; reasoning_effort none turns it off.",
                "hugging_face_id": "moonshotai/Kimi-K3.1-Pro",
                "quantization": "mxfp4",
                "context_length": 1048576,
                "max_input_tokens": 1048576,
                "max_output_length": 65536,
                "max_output_tokens": 65536,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "json_mode", "structured_outputs", "reasoning"],
                "supported_sampling_parameters": ["temperature", "max_tokens"],
                "pricing": {
                    "prompt": "0.0000025",
                    "completion": "0.0000125",
                    "input_cache_read": "0.00000025"
                },
                "reasoning": {
                    "levels": ["minimal", "low", "medium", "high", "xhigh", "max"],
                    "default_level": null,
                    "thinking_off": true,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 65536
                },
                "datacenters": [{"country_code": "US"}]
            },
            {
                "id": "minimax-m3.1-flash",
                "object": "model",
                "created": 1798502400,
                "owned_by": "runanywhere",
                "name": "MiniMax M3.1 Flash",
                "description": "MiniMax M3.1 Flash with a 1,000,000-token context window. It always reasons and does not show its reasoning.",
                "hugging_face_id": "MiniMaxAI/MiniMax-M3.1-Flash",
                "quantization": "mxfp8",
                "context_length": 1000000,
                "max_input_tokens": 1000000,
                "max_output_length": 131072,
                "max_output_tokens": 131072,
                "mode": "chat",
                "input_modalities": ["text"],
                "output_modalities": ["text"],
                "supported_features": ["tools", "structured_outputs"],
                "supported_sampling_parameters": ["max_tokens"],
                "pricing": {
                    "prompt": "0.00000016",
                    "completion": "0.00000064",
                    "input_cache_read": "0.000000016"
                },
                "reasoning": {
                    "levels": ["low", "medium", "high", "xhigh", "max"],
                    "default_level": null,
                    "thinking_off": false,
                    "budget_enforced": false,
                    "thinking_ceiling_tokens": 131072
                },
                "datacenters": [{"country_code": "US"}]
            }
        ]
    });

    let parsed = contract::ModelList::from_json(&models_json).expect("model list parses");
    assert_eq!(parsed.object, "list");
    assert_eq!(parsed.data.len(), 6);

    let ds1214 = &parsed.data[0];
    assert_eq!(ds1214.id, "deepseek-v4.1-flash-1214");
    assert_eq!(ds1214.created, Some(1798502400));
    assert_eq!(ds1214.owned_by, "runanywhere");
    assert_eq!(ds1214.quantization.as_deref(), Some("fp8"));
    assert_eq!(
        ds1214
            .pricing
            .as_ref()
            .and_then(|p| p.input_cache_read.as_deref()),
        Some("0.000000008")
    );
    assert_eq!(ds1214.datacenters.as_ref().map(|d| d.len()), Some(1));
    assert_eq!(
        ds1214.reasoning.as_ref().and_then(|r| r.default_level),
        Some(contract::ModelReasoningLevel::KHigh)
    );
    assert_eq!(
        ds1214.reasoning.as_ref().map(|r| r.thinking_ceiling_tokens),
        Some(65536)
    );

    let ergo = &parsed.data[3];
    assert_eq!(ergo.id, "ergo-1.0");
    assert_eq!(ergo.context_length, Some(1000000));
    assert_eq!(ergo.reasoning.as_ref().map(|r| r.thinking_off), Some(false));
    assert_eq!(ergo.reasoning.as_ref().and_then(|r| r.default_level), None);

    let kimi = &parsed.data[4];
    assert_eq!(kimi.id, "kimi-k3.1-pro");
    assert!(kimi
        .reasoning
        .as_ref()
        .is_some_and(|r| r.levels.contains(&contract::ModelReasoningLevel::KXhigh)));

    let catalog_json = serde_json::json!({
        "pricing_version": "new-infra-2026-12-29.1",
        "effective_from": "2026-12-29T00:00:00Z",
        "models": [
            {
                "id": "ergo-1.0",
                "display_name": "Ergo 1.0",
                "input_per_mtok": 1100000,
                "output_per_mtok": 3300000,
                "cached_input_per_mtok": 33000,
                "decisions_only": false,
                "decisions_image_input": false
            },
            {
                "id": "kimi-k3.1-pro",
                "display_name": "Kimi K3.1 Pro",
                "input_per_mtok": 2500000,
                "output_per_mtok": 12500000,
                "cached_input_per_mtok": 250000,
                "cache_write_per_mtok": 2500000,
                "decisions_only": false,
                "decisions_image_input": false
            }
        ]
    });
    let catalog = contract::ModelCatalogResponse::from_json(&catalog_json).expect("catalog parses");
    assert_eq!(catalog.pricing_version, "new-infra-2026-12-29.1");
    assert_eq!(catalog.effective_from, "2026-12-29T00:00:00Z");
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.models[0].id, "ergo-1.0");
    assert_eq!(catalog.models[0].input_per_mtok, 1100000);
    assert_eq!(catalog.models[0].cache_write_per_mtok, None);
    assert_eq!(catalog.models[1].id, "kimi-k3.1-pro");
    assert_eq!(catalog.models[1].output_per_mtok, 12500000);
    assert_eq!(catalog.models[1].cache_write_per_mtok, Some(2500000));
}
