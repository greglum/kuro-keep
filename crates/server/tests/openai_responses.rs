//! Real-Postgres integration tests for `/v1/responses` and `/v1/responses/{id}`.

mod gp_support;
mod responses_support;
#[path = "openai_responses/signature_boundaries.rs"]
mod signature_boundaries;
#[path = "openai_responses/thought_signature.rs"]
mod thought_signature;

use axum::http::{Method, StatusCode};
use gp_support::{json_of, setup};
use responses_support::{
    access, add_model, ap, bad, count_resp, ev_has, grant_gen, id_st, idem_key, new_key, ok, post_sse,
    raw_req, resp_uuid, send_json, set_store, setup_vllm_so, tools_payload, txt,
};
use serde_json::{Value, json};
use sqlx::types::Uuid;

#[tokio::test]
async fn openai_responses_stateless_streaming_tools_and_opt_in_persistence() {
    let h = setup().await;

    // 1. Privacy-by-default: store=false and omitted store run statelessly; store=true and GET 403.
    for store_opt in [Some(false), None] {
        let mut r = json!({ "model": h.model_id, "input": "Hello responses", "max_output_tokens": 32 });
        if let Some(s) = store_opt {
            r["store"] = json!(s);
        }
        let v = ok(&h, r).await;
        assert_eq!(
            (&v["object"], &v["status"]),
            (&json!("response"), &json!("completed"))
        );
        assert!(v["id"].as_str().is_some_and(|id| id.starts_with("resp_")));
        assert!(txt(&v).contains("Fixture answer:"));
        assert_eq!(v["usage"]["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(v["usage"]["output_tokens_details"]["reasoning_tokens"], 0);
    }
    assert_eq!(count_resp(&h).await, 0);

    bad(
        &h,
        json!({ "model": h.model_id, "input": "x", "store": true }),
        StatusCode::FORBIDDEN,
    )
    .await;
    let rand_id = format!("resp_{}", Uuid::new_v4().simple());
    id_st(
        &h,
        &h.app_host,
        Method::GET,
        &h.token,
        &rand_id,
        StatusCode::FORBIDDEN,
    )
    .await;

    // 2. text.format (json_schema capability + vllm forward), bad block 400, tools round-trip.
    let schema = json!({ "type": "object", "properties": { "answer": { "type": "string" } }, "required": ["answer"], "additionalProperties": false });
    let fmt_obj = json!({ "format": { "type": "json_schema", "name": "answer_schema", "description": "Structured", "schema": schema, "strict": true } });
    let fv = bad(
        &h,
        json!({ "model": h.model_id, "input": "JSON", "text": fmt_obj }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(fv["error"]["code"], "unsupported_capability");

    let seen = setup_vllm_so(&h, "so-vllm").await;
    let jv = ok(
        &h,
        json!({ "model": "so-vllm", "input": "Return JSON", "text": fmt_obj, "max_output_tokens": 32 }),
    )
    .await;
    assert_eq!(
        (&jv["text"]["format"]["name"], &jv["text"]["format"]["strict"]),
        (&json!("answer_schema"), &json!(true))
    );
    assert_eq!(txt(&jv), r#"{"answer":"ok"}"#);
    assert_eq!(
        seen.lock().expect("lock")[0]["response_format"]["json_schema"]["name"],
        "answer_schema"
    );

    bad(&h, json!({ "model": h.model_id, "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_image", "url": "https://x" }] }] }), StatusCode::BAD_REQUEST).await;

    let tv = ok(&h, json!({ "model": h.model_id, "input": "Check weather", "tools": tools_payload(), "tool_choice": { "type": "function", "name": "get_weather" }, "max_output_tokens": 32 })).await;
    assert_eq!(tv["output"][0]["type"], "function_call");
    let cid = tv["output"][0]["call_id"].as_str().expect("cid").to_owned();

    let rtv = ok(&h, json!({
        "model": h.model_id, "tools": tools_payload(), "max_output_tokens": 32,
        "input": [
            { "type": "message", "role": "user", "content": "Weather?" },
            { "type": "function_call", "call_id": cid, "name": "get_weather", "arguments": "{\"city\":\"SEA\"}" },
            { "type": "function_call_output", "call_id": cid, "output": "54F cloudy" }
        ]
    })).await;
    assert!(txt(&rtv).contains("54F cloudy"));

    // 3. Streaming SSE: monotonic sequence_number and named events.
    let evs = post_sse(
        &h,
        json!({ "model": h.model_id, "input": "Stream hello", "stream": true, "max_output_tokens": 32 }),
    )
    .await;
    assert_eq!(
        (
            evs[0].0.as_str(),
            evs[1].0.as_str(),
            evs.last().expect("l").0.as_str()
        ),
        ("response.created", "response.in_progress", "response.completed")
    );
    for (idx, (_, payload)) in evs.iter().enumerate() {
        assert_eq!(payload["sequence_number"], idx as u64);
    }
    assert!(ev_has(&evs, "response.output_text.delta") && ev_has(&evs, "response.output_text.done"));

    // 4. Opt-in store_threads: mandatory PII/secret redaction in DB + GET /v1/responses/{id}.
    set_store(&h, true).await;
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let audit_gid = format!("resp-audit-{tag}");
    let gr = json!({ "id": audit_gid, "display_name": "resp-audit", "app_id": h.app_id, "stage": "both", "action": "audit", "priority": 5, "rules": [{ "kind": "pii", "kinds": ["ssn", "email"] }] });
    ap(&h, "/api/v1/admin/guardrails", gr).await;
    let pv = ok(
        &h,
        json!({
            "model": h.model_id, "max_output_tokens": 32,
            "instructions": format!("Secret {}{}", "sk-ant-api03-", "abcdefghijklmnopqrstuvwxyz123456"),
            "input": "Email alice@example.com SSN 123-45-6789",
            "metadata": { "contact": "bob@example.com", "tag": "t1" }
        }),
    )
    .await;
    let pii_id = pv["id"].as_str().expect("id").to_owned();
    let (db_inst, db_in, db_out, db_meta): (Option<String>, Value, Value, Value) = sqlx::query_as(
        "SELECT instructions, input_items, output_items, metadata FROM responses WHERE id = $1",
    )
    .bind(resp_uuid(&pii_id))
    .fetch_one(&h.db)
    .await
    .expect("row");
    let inst = db_inst.expect("inst");
    assert!(!inst.contains("sk-ant-api03-") && inst.contains("[REDACTED:SECRET_KEY]"));
    assert!(!db_in.to_string().contains("alice@example.com") && !db_in.to_string().contains("123-45-6789"));
    assert!(!db_out.to_string().contains("alice@example.com") && !db_out.to_string().contains("123-45-6789"));
    assert!(!db_meta.to_string().contains("bob@example.com") && db_meta["tag"] == "t1");

    let gv = id_st(&h, &h.app_host, Method::GET, &h.token, &pii_id, StatusCode::OK).await;
    assert!(
        !gv["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("sk-ant-api03-")
    );
    assert!(!gv["output"].to_string().contains("alice@example.com"));
    assert!(!gv["metadata"].to_string().contains("bob@example.com"));

    let before = count_resp(&h).await;
    let err = bad(
        &h,
        json!({
            "model": h.model_id, "tools": tools_payload(), "max_output_tokens": 32,
            "input": [
                { "type": "message", "role": "user", "content": "Weather?" },
                { "type": "function_call", "call_id": "call@example.com", "name": "get_weather", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "call@example.com", "output": "54F cloudy" }
            ]
        }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(err["error"]["code"], "content_filter");
    assert_eq!(count_resp(&h).await, before);
}

#[tokio::test]
async fn openai_responses_chaining_idor_optout_guardrail_and_failover() {
    let h = setup().await;
    set_store(&h, true).await;

    // 1. Multi-turn previous_response_id with streaming tool call, no instruction carryover, and depth cap.
    let evs1 = post_sse(&h, json!({ "model": h.model_id, "instructions": "Be concise helper", "input": "[[tool-call]] Weather", "tools": tools_payload(), "stream": true, "max_output_tokens": 32 })).await;
    assert!(
        ev_has(&evs1, "response.function_call_arguments.delta")
            && ev_has(&evs1, "response.function_call_arguments.done")
    );
    let done1 = &evs1.last().expect("done1").1["response"];
    let r1_id = done1["id"].as_str().expect("r1").to_owned();
    let cid = done1["output"][0]["call_id"].as_str().expect("cid").to_owned();

    // A provider can stream an assistant text segment after a function call.
    sqlx::query("UPDATE responses SET output_items = output_items || $2::jsonb WHERE id = $1")
        .bind(resp_uuid(&r1_id))
        .bind(json!([{
            "type": "message", "role": "assistant",
            "content": [{ "type": "output_text", "text": "Checking the forecast." }]
        }]))
        .execute(&h.db)
        .await
        .expect("append streamed text item");

    let v2 = ok(&h, json!({ "model": h.model_id, "previous_response_id": r1_id, "input": [{ "type": "function_call_output", "call_id": cid, "output": "54F sunny" }], "tools": tools_payload(), "max_output_tokens": 32 })).await;
    let r2_id = v2["id"].as_str().expect("r2").to_owned();
    assert_eq!(v2["previous_response_id"], r1_id);
    assert!(txt(&v2).contains("54F sunny"));
    assert!(h.rec.prompts().pop().expect("p2")["system"].is_null());

    let v3 = ok(&h, json!({ "model": h.model_id, "previous_response_id": r2_id, "input": "Thanks", "max_output_tokens": 32 })).await;
    let r3_uuid = resp_uuid(v3["id"].as_str().expect("r3"));
    let d3: i32 = sqlx::query_scalar("SELECT chain_depth FROM responses WHERE id = $1")
        .bind(r3_uuid)
        .fetch_one(&h.db)
        .await
        .expect("d");
    assert_eq!(d3, 3);
    sqlx::query("UPDATE responses SET chain_depth = 64 WHERE id = $1")
        .bind(r3_uuid)
        .execute(&h.db)
        .await
        .expect("d64");
    bad(
        &h,
        json!({ "model": h.model_id, "previous_response_id": v3["id"], "input": "deep" }),
        StatusCode::BAD_REQUEST,
    )
    .await;

    // 2. Cross-principal and cross-app IDOR -> uniform 404.
    let other_id = Uuid::new_v4();
    sqlx::query("INSERT INTO principals (id, issuer, subject, is_operator) VALUES ($1,'http://localhost:9090',$2,false)").bind(other_id).bind(format!("sub-{other_id}")).execute(&h.db).await.expect("p");
    access(&h, other_id, &h.app_id).await;
    grant_gen(&h, &h.app_id, Some(other_id), &h.model_id).await;
    let other_tok = new_key(&h, "ok", &h.app_id, other_id).await;

    let app_b = format!("appb-{}", &Uuid::new_v4().simple().to_string()[..8]);
    ap(
        &h,
        "/api/v1/admin/apps",
        json!({ "id": app_b, "display_name": "B", "enabled": true, "store_threads": true }),
    )
    .await;
    access(&h, h.user_id, &app_b).await;
    grant_gen(&h, &app_b, None, &h.model_id).await;
    let appb_tok = new_key(&h, "ak", &app_b, h.user_id).await;

    for (host, tok) in [(&h.app_host, &other_tok), (&h.mgmt_host, &appb_tok)] {
        id_st(&h, host, Method::GET, tok, &r2_id, StatusCode::NOT_FOUND).await;
        id_st(&h, host, Method::DELETE, tok, &r2_id, StatusCode::NOT_FOUND).await;
        send_json(
            &h,
            host,
            Method::POST,
            "/v1/responses",
            tok,
            Some(json!({ "model": h.model_id, "previous_response_id": r2_id, "input": "x" })),
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    // 3. Output guardrail block refuses storage (sync & stream).
    let tag = &Uuid::new_v4().simple().to_string()[..8];
    let blk_gid = format!("resp-block-{tag}");
    let blk = json!({ "id": blk_gid, "display_name": "resp-block", "app_id": h.app_id, "stage": "output", "action": "block", "priority": 5, "rules": [{ "kind": "regex", "name": "forbid", "pattern": "forbidden_reply" }] });
    ap(&h, "/api/v1/admin/guardrails", blk).await;
    let before = count_resp(&h).await;
    let bv = bad(
        &h,
        json!({ "model": h.model_id, "input": "say forbidden_reply" }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(bv["error"]["code"], "content_filter");
    let blk_evs = post_sse(
        &h,
        json!({ "model": h.model_id, "input": "say forbidden_reply", "stream": true }),
    )
    .await;
    assert_eq!(blk_evs.last().expect("blk").0, "response.failed");
    assert!(!ev_has(&blk_evs, "response.completed"));
    assert_eq!(count_resp(&h).await, before);

    // Managed prompt omits system_template from instructions; input-redacted instructions stay redacted; PII metadata key fails closed.
    let in_email_gid = format!("resp-in-email-{tag}");
    let prompt_id = format!("resp-prompt-{tag}");
    let prompt_ref = format!("{prompt_id}@1");
    ap(&h, "/api/v1/admin/guardrails", json!({ "id": in_email_gid, "display_name": "In Email", "app_id": h.app_id, "stage": "input", "action": "redact", "priority": 1, "rules": [{ "kind": "pii", "kinds": ["email"] }] })).await;
    ap(&h, "/api/v1/admin/prompts", json!({ "id": prompt_id, "display_name": "RP", "description": "D", "app_id": h.app_id, "system_template": "SECRET_MANAGED_SYS", "user_template": "hi", "variables": [] })).await;
    let (ps, _, pb) = raw_req(&h, &h.app_host, Method::POST, "/v1/responses", &h.token, &[("x-kurokeep-prompt", prompt_ref.as_str())], Some(json!({ "model": h.model_id, "instructions": "Caller bob@example.com", "input": "ping", "max_output_tokens": 32 }))).await;
    assert_eq!(ps, StatusCode::OK, "{}", String::from_utf8_lossy(&pb));
    let pr = json_of(&pb);
    let inst_out = pr["instructions"].as_str().expect("inst");
    assert!(!inst_out.contains("SECRET_MANAGED_SYS") && !inst_out.contains("bob@example.com"));
    let pre_cnt = count_resp(&h).await;
    bad(
        &h,
        json!({ "model": h.model_id, "input": "ok", "metadata": { "alice@example.com": "bad" } }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(count_resp(&h).await, pre_cnt);

    // 4. Opt-out fencing & self-erasure when store_threads is off.
    set_store(&h, false).await;
    set_store(&h, true).await;
    id_st(
        &h,
        &h.app_host,
        Method::GET,
        &h.token,
        &r2_id,
        StatusCode::NOT_FOUND,
    )
    .await;
    bad(
        &h,
        json!({ "model": h.model_id, "previous_response_id": r2_id, "input": "stale" }),
        StatusCode::NOT_FOUND,
    )
    .await;

    set_store(&h, false).await;
    id_st(
        &h,
        &h.app_host,
        Method::GET,
        &h.token,
        &r2_id,
        StatusCode::FORBIDDEN,
    )
    .await;
    let dv = id_st(&h, &h.app_host, Method::DELETE, &h.token, &r2_id, StatusCode::OK).await;
    assert_eq!(dv, json!({ "id": r2_id, "object": "response", "deleted": true }));
    let r3_prev: Option<Uuid> =
        sqlx::query_scalar("SELECT previous_response_id FROM responses WHERE id = $1")
            .bind(r3_uuid)
            .fetch_one(&h.db)
            .await
            .expect("r3");
    assert!(r3_prev.is_none());

    // 5. Route failover + Idempotency-Key replay.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let dead = closed.local_addr().expect("addr");
    drop(closed);
    let bad_m = format!("bad-resp-{}", &Uuid::new_v4().simple().to_string()[..8]);
    add_model(
        &h,
        &bad_m,
        json!({ "provider": "http_fixture", "endpoint": format!("http://{dead}") }),
    )
    .await;
    let route_id = format!("resp-failover-{tag}");
    let rt = json!({ "id": route_id, "display_name": "Failover", "app_id": h.app_id, "strategy": "failover", "targets": [{ "resource_id": bad_m, "weight": 100 }, { "resource_id": h.model_id, "weight": 50 }], "enabled": true });
    ap(&h, "/api/v1/admin/routes", rt).await;

    let key = idem_key("resp-failover0001");
    let fbody = json!({ "model": route_id, "input": "Failover", "max_output_tokens": 32 });
    let db_before = h.rec.total();
    let (fs, fh, fb) = raw_req(
        &h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        &[("idempotency-key", &key)],
        Some(fbody.clone()),
    )
    .await;
    assert_eq!(fs, StatusCode::OK, "failover: {}", String::from_utf8_lossy(&fb));
    assert_eq!(
        fh.get("x-kurokeep-model").and_then(|v| v.to_str().ok()),
        Some(h.model_id.as_str())
    );
    assert_eq!(
        fh.get("x-kurokeep-route").and_then(|v| v.to_str().ok()),
        Some(route_id.as_str())
    );
    assert_eq!(h.rec.total(), db_before + 1);

    let (rs, _, rb) = raw_req(
        &h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        &[("idempotency-key", &key)],
        Some(fbody),
    )
    .await;
    assert_eq!(rs, StatusCode::OK);
    let rv = json_of(&rb);
    assert_eq!(
        (&rv["duplicate"], &rv["billing_state"]),
        (&json!(true), &json!("settled"))
    );
    assert_eq!(h.rec.total(), db_before + 1);

    // Stream mode toggle on same key -> 409 conflict, plus Wave 3 protocol edge cases.
    let (cs, _, _) = raw_req(
        &h,
        &h.app_host,
        Method::POST,
        "/v1/responses",
        &h.token,
        &[("idempotency-key", &key)],
        Some(json!({ "model": route_id, "input": "Failover", "max_output_tokens": 32, "stream": true })),
    )
    .await;
    assert_eq!(cs, StatusCode::CONFLICT);
    let tok_ok = ok(
        &h,
        json!({ "model": h.model_id, "input": "hi", "parallel_tool_calls": false, "text": { "verbosity": "low" }, "max_output_tokens": 32 }),
    )
    .await;
    assert_eq!(tok_ok["status"], "completed");
    bad(
        &h,
        json!({ "model": h.model_id, "input": "hi", "text": { "verbosity": "extreme" } }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let rs_err = bad(
        &h,
        json!({ "model": h.model_id, "input": "hi", "reasoning": { "summary": "auto" } }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(rs_err["error"]["code"], "unsupported_option");
    bad(
        &h,
        json!({ "model": h.model_id, "input": "hi", "metadata": { "$serde_json::private::RawValue": "1" } }),
        StatusCode::BAD_REQUEST,
    )
    .await;

    // 6. Retention pruning removes expired rows.
    sqlx::query("UPDATE responses SET created_at = now() - interval '90 days' WHERE id = $1")
        .bind(r3_uuid)
        .execute(&h.db)
        .await
        .expect("backdate");
    resources::prune(&h.kernel).await;
    let r3_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM responses WHERE id = $1)")
        .bind(r3_uuid)
        .fetch_one(&h.db)
        .await
        .expect("ex");
    assert!(!r3_exists);
}
