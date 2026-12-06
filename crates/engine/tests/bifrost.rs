use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use plugah_domain::{Budget, Operation};
use plugah_engine::{
    config::{Config, ProviderKind},
    planning::inventory,
    runtime::{Control, Coordinator},
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::{net::TcpListener, sync::watch};

#[derive(Default)]
struct Gateway {
    calls: Mutex<BTreeMap<String, usize>>,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    billed: AtomicUsize,
}

async fn complete(State(gateway): State<Arc<Gateway>>, Json(body): Json<Value>) -> Response {
    assert_eq!(body["response_format"]["type"], "json_schema");
    assert!(body["response_format"]["json_schema"]["schema"].is_object());
    let n = gateway.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    gateway.peak.fetch_max(n, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let Some(text) = body["messages"][1]["content"].as_str() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let input: Value = serde_json::from_str(text).unwrap();
    let draft = input.get("draft");
    let sku = draft.unwrap_or(&input["data"])["sku"]
        .as_str()
        .unwrap_or("summary");
    let key = format!("{sku}-{}", draft.is_some());
    let count = {
        let mut calls = gateway.calls.lock().unwrap();
        let count = calls.entry(key).or_default();
        *count += 1;
        *count
    };
    gateway.in_flight.fetch_sub(1, Ordering::SeqCst);
    if sku == "SKU-02" && draft.is_none() && count == 1 {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "0")]).into_response();
    }
    let output = if draft.is_some() {
        json!({"accepted":sku != "SKU-01" || count > 1,"feedback":"Use the assigned count"})
    } else if sku == "summary" {
        let reports = input["dependencies"].as_object().unwrap();
        let recount: Vec<_> = reports
            .values()
            .filter(|item| item["recount"] == true)
            .map(|item| item["sku"].clone())
            .collect();
        json!({"checked":reports.len(),"recount_skus":recount})
    } else if sku == "SKU-03" && count == 1 {
        json!("contract failure")
    } else {
        let difference = input["data"]["observed"].as_i64().unwrap()
            - input["data"]["expected"].as_i64().unwrap();
        json!({"sku":sku,"difference":difference,"recount":difference != 0})
    };
    gateway.billed.fetch_add(1, Ordering::SeqCst);
    Json(json!({"choices":[{"message":{"content":output.to_string()},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":6}})).into_response()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gateway_routes_share_capacity_and_settle_retries_and_manager_revision() -> Result<()> {
    let gateway = Arc::new(Gateway::default());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1/chat/completions", listener.local_addr()?);
    let app = Router::new()
        .route("/v1/chat/completions", post(complete))
        .with_state(gateway.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let state = tempdir()?;
    let mut config = Config::fixture(2);
    config.backends.get_mut("local").unwrap().provider = ProviderKind::Bifrost {
        chat_url: url,
        key_env: None,
    };
    let route = config.routes.get_mut("default").unwrap();
    route.input_price = 1_000_000;
    route.output_price = 1_000_000;
    route.json_schema_mode = true;
    let alias = route.clone();
    config.routes.insert("alternate".into(), alias);
    let mut plan = inventory(3, "default", true)?;
    let Operation::Model(ref mut turn) = plan.organization.tasks[1].operation else {
        panic!("expected model task")
    };
    turn.route = "alternate".into();
    plan.brief.budget = Budget {
        soft_micros: 50_000,
        hard_micros: 100_000,
    };
    let control = Control::open(state.path(), config)?;
    let id = control.submit(plan.clone()).await?;
    let fixture = Control::open(state.path(), Config::fixture(2))?;
    let error = fixture
        .submit(inventory(1, "default", false)?)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("state is configured for bifrost")
    );
    let coordinator = Coordinator::start(state.path(), control.clone())?;
    let (_hold, rx) = watch::channel(false);
    tokio::time::timeout(Duration::from_secs(10), coordinator.drive(Some(&id), rx)).await??;
    let run = control.store.snapshot(&id).await?.unwrap();
    assert_eq!(run.state, "succeeded");
    assert_eq!(gateway.peak.load(Ordering::SeqCst), 2);
    assert_eq!(
        run.spent_micros,
        16 * gateway.billed.load(Ordering::SeqCst) as i64
    );
    assert_eq!(run.reserved_micros, 0);
    assert_eq!(run.tasks["stock-01"].work_attempts, 2);
    assert_eq!(run.tasks["stock-02"].work_attempts, 2);
    assert_eq!(run.tasks["stock-03"].work_attempts, 2);
    let events = control.store.events(&id, 0, 100).await?;
    assert!(events.iter().any(|event| event.kind == "review_rejected"));
    assert!(
        events
            .iter()
            .any(|event| event.kind == "retry_scheduled"
                && event.data["reason"] == "Bifrost HTTP 429")
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == "dispatched" && event.data["route"] == "alternate")
    );
    server.abort();
    Ok(())
}
