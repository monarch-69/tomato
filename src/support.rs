// M7 AI support: answers "where is my order?" / "why is it late?" from real order data.
//
// Flow: load the order's facts once -> classify the delay with rules -> let an LLM answer using
// tools that read those facts -> if every model fails or skips the tools, answer from the rules.
// The tools take no arguments: they only ever see the caller's own order, so the model cannot
// look up other orders or invent ids. The response's `status` always comes from the database.

use std::time::Duration;

use actix_web::{get, post, web, HttpResponse};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    auth::{AuthUser, Role},
    config::AppState,
    error::AppError,
    helpers::{fetch_order, tracking_snapshot, Tracking},
};

// ---------- providers ----------

/// One OpenAI-compatible chat-completions endpoint (Claude and Gemini both offer one).
#[derive(Clone)]
pub struct LlmProvider {
    pub model: String,
    pub url: String,
    pub key: String,
}

/// Gemini chat models that support tools, checked against Google's model list (Dec 2026), fastest first.
/// Left out: 2.5 models (only for keys that used them before), 2.0 and *-pro-preview 3.0 (shut down),
/// and image, audio, TTS, embedding and live models (they can't do chat with tools).
const GEMINI_MODELS: &str = "gemini-3.8-flash,gemini-3.6-flash,gemini-3.5-flash-lite,gemini-3.1-flash-lite,\
gemini-3-flash-preview,gemini-4-argon,gemini-3.1-pro-preview";

/// Every Gemini model, in order. No key = no models, and answers come from the rules.
pub fn providers_from_env() -> Vec<LlmProvider> {
    let var = |k: &str, default: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string());
    let key = var("GEMINI_API_KEY", "");
    if key.is_empty() {
        return Vec::new();
    }
    let url = var("GEMINI_URL", "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions");
    var("GEMINI_MODELS", GEMINI_MODELS)
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|model| LlmProvider { model: model.to_string(), url: url.clone(), key: key.clone() })
        .collect()
}

/// At startup, drop models the key cannot see, using each endpoint's model list (GET .../models).
/// If a list can't be fetched (network, endpoint without one), its models are kept, so startup never fails.
pub async fn only_available(http: &reqwest::Client, providers: Vec<LlmProvider>) -> Vec<LlmProvider> {
    let mut lists: Vec<(String, Option<Vec<String>>)> = Vec::new(); // one fetch per endpoint
    let mut kept = Vec::new();
    for p in providers {
        let models_url = p.url.replace("/chat/completions", "/models");
        if !lists.iter().any(|(u, _)| *u == models_url) {
            let ids = fetch_model_ids(http, &models_url, &p.key).await;
            if ids.is_none() {
                tracing::warn!(url = %models_url, "could not list models; keeping the configured ones");
            }
            lists.push((models_url.clone(), ids));
        }
        match &lists.iter().find(|(u, _)| *u == models_url).unwrap().1 {
            Some(ids) if !ids.contains(&p.model) => tracing::warn!(model = %p.model, "model not available for this key; skipped"),
            _ => kept.push(p),
        }
    }
    tracing::info!(models = ?kept.iter().map(|p| p.model.as_str()).collect::<Vec<_>>(), "support models in order");
    kept
}

async fn fetch_model_ids(http: &reqwest::Client, url: &str, key: &str) -> Option<Vec<String>> {
    let r = http.get(url).bearer_auth(key).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    let body: Value = r.json().await.ok()?;
    // Gemini returns "models/gemini-3.8-flash"; OpenAI-style lists return the bare id
    let ids = body["data"].as_array()?.iter()
        .filter_map(|m| m["id"].as_str())
        .map(|id| id.trim_start_matches("models/").to_string())
        .collect();
    Some(ids)
}

const LLM_CALL_TIMEOUT_SECS: u64 = 8; // one model call; a slower model is skipped

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(LLM_CALL_TIMEOUT_SECS)).build().unwrap_or_default()
}

// ---------- order facts and delay rules ----------

/// Everything the answer may use, read once at the start of the request.
pub struct OrderFacts {
    pub tracking: Tracking,
    pub created_at: f64,
    pub events: Vec<(String, Option<String>, f64)>, // (kind, note, unix seconds)
    pub now: f64,
}

async fn load_facts(state: &AppState, order_id: Uuid) -> Result<OrderFacts, AppError> {
    let pool = &state.db_conn_pool;
    let tracking = tracking_snapshot(pool, &mut state.redis_conn_man.clone(), order_id).await?;
    // "now" comes from Postgres, the same clock as the event times (the app clock is whole seconds)
    let (created_at, now): (f64, f64) = sqlx::query_as(
        "SELECT EXTRACT(EPOCH FROM created_at)::float8, EXTRACT(EPOCH FROM now())::float8 FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_one(pool)
    .await?;
    let events: Vec<(String, Option<String>, f64)> = sqlx::query_as(
        "SELECT status, note, EXTRACT(EPOCH FROM created_at)::float8 FROM order_events WHERE order_id = $1 ORDER BY id",
    )
    .bind(order_id)
    .fetch_all(pool)
    .await?;
    Ok(OrderFacts { tracking, created_at, events, now })
}

// Minutes allowed in each stage before we call it late
const PAYMENT_MINS: f64 = 5.0;
const ACCEPT_MINS: f64 = 10.0;
const PREP_MINS: f64 = 20.0;
const FIND_RIDER_MINS: f64 = 3.0;
const PICKUP_MINS: f64 = 10.0;
const DELIVERY_MINS: f64 = 30.0;

#[derive(Debug, PartialEq, serde::Serialize)]
pub struct Delay {
    pub late: bool,
    pub reason: &'static str,
    pub detail: &'static str,
    pub minutes_in_stage: f64,
}

/// Rule-based delay reason, for customers ("why is it late?") and for ops.
pub fn classify_delay(
    status: &str,
    payment_status: &str,
    has_rider: bool,
    events: &[(String, Option<String>, f64)],
    created_at: f64,
    now: f64,
) -> Delay {
    // The stage starts at the latest event of that kind (or when the order was placed)
    let since = |kinds: &[&str]| {
        events.iter().rev().find(|(k, _, _)| kinds.contains(&k.as_str())).map(|e| e.2).unwrap_or(created_at)
    };
    let mins = |from: f64| ((now - from) / 60.0 * 10.0).round() / 10.0;
    let no_rider_seen = events.iter().any(|(k, _, _)| k == "NO_RIDER");

    let (late, reason, detail, m) = match status {
        "CANCELLED" => (false, "CANCELLED", "The order was cancelled.", mins(since(&["CANCELLED"]))),
        "DELIVERED" => {
            let total = mins(created_at) - mins(since(&["DELIVERED"]));
            (false, "DELIVERED", "The order was delivered.", total)
        }
        "PLACED" if payment_status != "PAID" => {
            let m = mins(created_at);
            (m > PAYMENT_MINS, if m > PAYMENT_MINS { "PAYMENT_PENDING" } else { "ON_TIME" },
             "Waiting for the payment to be confirmed.", m)
        }
        "PLACED" => {
            let m = mins(since(&["PAID"]));
            (m > ACCEPT_MINS, if m > ACCEPT_MINS { "RESTAURANT_NOT_ACCEPTING" } else { "ON_TIME" },
             "Paid; waiting for the restaurant to accept.", m)
        }
        "ACCEPTED" => {
            let m = mins(since(&["ACCEPTED"]));
            (m > PREP_MINS, if m > PREP_MINS { "RESTAURANT_SLOW" } else { "ON_TIME" },
             "The restaurant is preparing the food.", m)
        }
        "READY" if !has_rider => {
            let m = mins(since(&["READY"]));
            let late = no_rider_seen || m > FIND_RIDER_MINS;
            (late, if late { "NO_RIDER_AVAILABLE" } else { "ON_TIME" },
             "Food is ready; looking for a free rider nearby.", m)
        }
        "READY" => {
            let m = mins(since(&["ASSIGNED"]));
            (m > PICKUP_MINS, if m > PICKUP_MINS { "RIDER_SLOW_TO_PICKUP" } else { "ON_TIME" },
             "A rider is on the way to the restaurant.", m)
        }
        "PICKED_UP" => {
            let m = mins(since(&["PICKED_UP"]));
            (m > DELIVERY_MINS, if m > DELIVERY_MINS { "DELIVERY_SLOW" } else { "ON_TIME" },
             "The rider has the food and is on the way.", m)
        }
        _ => (false, "UNKNOWN", "Unknown status.", 0.0),
    };
    Delay { late, reason, detail, minutes_in_stage: m }
}

fn delay_of(f: &OrderFacts) -> Delay {
    let t = &f.tracking;
    classify_delay(&t.status, &t.payment_status, t.rider_id.is_some(), &f.events, f.created_at, f.now)
}

// ---------- tools ----------

fn tool_specs() -> Value {
    let tool = |name: &str, description: &str| json!({
        "type": "function",
        "function": { "name": name, "description": description, "parameters": { "type": "object", "properties": {} } }
    });
    json!([
        tool("get_order_status", "Current status, payment status, whether a rider is assigned, and minutes since the order was placed."),
        tool("get_live_tracking", "Rider's last known location, remaining route distance (km) and ETA (seconds). ETA is null until a rider is assigned."),
        tool("get_order_timeline", "Every event of the order in order: PLACED, PAID, ACCEPTED, READY, OFFERED, NO_RIDER, ASSIGNED, PICKED_UP, DELIVERED, CANCELLED, with minutes ago."),
        tool("classify_delay", "Whether the order is late, the reason code and a plain explanation."),
    ])
}

/// Runs one tool against the already-loaded facts. Unknown tools get an error message, not a guess.
pub fn run_tool(name: &str, f: &OrderFacts) -> Value {
    let t = &f.tracking;
    let mins_ago = |at: f64| ((f.now - at) / 60.0 * 10.0).round() / 10.0;
    match name {
        "get_order_status" => json!({
            "order_id": t.order_id, "status": t.status, "payment_status": t.payment_status,
            "rider_assigned": t.rider_id.is_some(), "minutes_since_placed": mins_ago(f.created_at),
        }),
        "get_live_tracking" => json!({
            "status": t.status, "rider_location": t.rider_location,
            "distance_km": t.distance_km, "eta_seconds": t.eta_seconds,
        }),
        "get_order_timeline" => json!(f.events.iter()
            .map(|(kind, note, at)| json!({ "event": kind, "note": note, "minutes_ago": mins_ago(*at) }))
            .collect::<Vec<_>>()),
        "classify_delay" => json!(delay_of(f)),
        other => json!({ "error": format!("unknown tool {other}") }),
    }
}

const SYSTEM_PROMPT: &str = "You are the support assistant for Tomato, a food delivery app. \
Answer the customer's question about their one order. Use ONLY facts returned by the tools: \
always call get_order_status first; call get_live_tracking for where the order is or how long it will take; \
call classify_delay and get_order_timeline for why it is late. Never guess or invent a status, time, \
rider, reason or ETA; if the tools do not say, say you do not know. Reply in 1-3 short, friendly sentences \
in simple English, giving times in minutes.";

// ---------- the agent loop ----------

const MAX_STEPS: usize = 5;
const ASK_BUDGET_SECS: u64 = 25; // whole fallback chain; then the rules answer

/// One chat-completions call. No retry on the same model: when it is slow or overloaded,
/// the caller moves on to the next model, which is the retry.
async fn chat(http: &reqwest::Client, p: &LlmProvider, messages: &[Value]) -> Result<Value, String> {
    // Gemini 3 counts its thinking inside max_tokens, so leave room for it and the short answer
    let body = json!({ "model": p.model, "messages": messages, "tools": tool_specs(),
                       "tool_choice": "auto", "max_tokens": 2048, "temperature": 0.2 });
    let r = http.post(&p.url).bearer_auth(&p.key).json(&body).send().await.map_err(|e| {
        if e.is_timeout() { format!("no reply within {LLM_CALL_TIMEOUT_SECS} s") } else { e.to_string() }
    })?;
    if !r.status().is_success() {
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        return Err(format!("HTTP {status}: {}", text.chars().take(200).collect::<String>()));
    }
    r.json::<Value>().await.map_err(|e| e.to_string())
}

/// The model may call tools up to MAX_STEPS times. Returns (answer, tools used).
async fn run_agent(http: &reqwest::Client, p: &LlmProvider, question: &str, f: &OrderFacts) -> Result<(String, Vec<String>), String> {
    let mut messages = vec![
        json!({ "role": "system", "content": SYSTEM_PROMPT }),
        json!({ "role": "user", "content": question }),
    ];
    let mut used = Vec::new();
    for _ in 0..MAX_STEPS {
        let reply = chat(http, p, &messages).await?;
        let msg = reply["choices"][0]["message"].clone();
        if msg.is_null() {
            return Err(format!("no message in reply: {reply}"));
        }
        // Sent back exactly as received: Gemini needs its thought signature kept with tool calls
        messages.push(msg.clone());
        let calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
        if calls.is_empty() {
            let text = msg["content"].as_str().unwrap_or("").trim().to_string();
            return if text.is_empty() { Err("empty answer".into()) } else { Ok((text, used)) };
        }
        for call in calls {
            let name = call["function"]["name"].as_str().unwrap_or("").to_string();
            let result = run_tool(&name, f);
            messages.push(json!({ "role": "tool", "tool_call_id": call["id"], "content": result.to_string() }));
            used.push(name);
        }
    }
    Err("too many tool steps".into())
}

/// Answer with no model at all: plain sentences built from the same facts.
pub fn rules_answer(question: &str, f: &OrderFacts) -> String {
    let t = &f.tracking;
    let eta = t.eta_seconds.map(|s| ((s as f64) / 60.0).ceil().max(1.0) as i64);
    let mut answer = match (t.status.as_str(), t.payment_status.as_str()) {
        ("PLACED", p) if p != "PAID" => "Your order is placed and we are waiting for the payment to be confirmed.".to_string(),
        ("PLACED", _) => "Your payment is confirmed and the restaurant will accept your order soon.".to_string(),
        ("ACCEPTED", _) => "The restaurant is preparing your food.".to_string(),
        ("READY", _) if t.rider_id.is_none() => "Your food is ready and we are finding a rider for it.".to_string(),
        ("READY", _) => format!("A rider is on the way to the restaurant{}.",
            eta.map(|m| format!("; your food should reach you in about {m} min")).unwrap_or_default()),
        ("PICKED_UP", _) => format!("Your rider has picked up your food{}.",
            eta.map(|m| format!(" and is about {m} min away")).unwrap_or_default()),
        ("DELIVERED", _) => "Your order has been delivered.".to_string(),
        ("CANCELLED", _) => "Your order was cancelled.".to_string(),
        _ => "I could not find the status of this order.".to_string(),
    };
    let d = delay_of(f);
    let asks_why = ["late", "delay", "why", "slow", "taking"].iter().any(|w| question.to_lowercase().contains(w));
    if d.late || asks_why {
        answer.push(' ');
        answer.push_str(match d.reason {
            "PAYMENT_PENDING" => "It is delayed because the payment has not been confirmed yet.",
            "RESTAURANT_NOT_ACCEPTING" => "It is delayed because the restaurant has not accepted it yet.",
            "RESTAURANT_SLOW" => "It is delayed because the restaurant is taking longer than usual to prepare it.",
            "NO_RIDER_AVAILABLE" => "It is delayed because no rider is free nearby right now; we keep trying.",
            "RIDER_SLOW_TO_PICKUP" => "It is delayed because the rider is taking longer to reach the restaurant.",
            "DELIVERY_SLOW" => "It is delayed because the delivery is taking longer than usual.",
            _ => "It is not running late right now.",
        });
    }
    answer
}

// ---------- endpoints ----------

#[derive(Deserialize)]
pub struct AskReq {
    #[serde(alias = "message", alias = "query")]
    question: String,
    order_id: Option<Uuid>,
}

#[post("/api/support/ask")]
pub async fn ask(auth: AuthUser, body: web::Json<AskReq>, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    auth.require(&[Role::Customer, Role::Admin])?;
    let question = body.question.trim();
    if question.is_empty() || question.len() > 1000 {
        return Err(AppError::Validation("question must be 1-1000 characters".into()));
    }
    let pool = &state.db_conn_pool;
    // Without an order id, a customer means their latest order
    let order_id = match (body.order_id, auth.role) {
        (Some(id), _) => id,
        (None, Role::Customer) => sqlx::query_scalar("SELECT id FROM orders WHERE customer_id = $1 ORDER BY created_at DESC LIMIT 1")
            .bind(auth.id)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| AppError::NotFound("you have no orders yet".into()))?,
        (None, _) => return Err(AppError::Validation("order_id is required".into())),
    };
    fetch_order(pool, &auth, order_id).await?; // 404 unless it is theirs

    let facts = load_facts(&state, order_id).await?;
    // Try each model in order; stop at the first grounded answer or when the time budget is spent
    let try_models = async {
        for p in &state.llm {
            match run_agent(&state.http, p, question, &facts).await {
                // An answer that used no tool is not grounded, so it is not trusted
                Ok((text, used)) if !used.is_empty() => return Some((text, p.model.clone(), used)),
                Ok(_) => tracing::warn!(model = %p.model, "model answered without tools; trying the next one"),
                Err(e) => tracing::warn!(model = %p.model, error = %e, "model failed; trying the next one"),
            }
        }
        None
    };
    let answer = actix_web::rt::time::timeout(Duration::from_secs(ASK_BUDGET_SECS), try_models).await.unwrap_or_else(|_| {
        tracing::warn!("support models ran out of time; answering from rules");
        None
    });
    let (text, answered_by, tools_used) = answer.unwrap_or_else(|| (rules_answer(question, &facts), "rules".to_string(), Vec::new()));

    let t = &facts.tracking;
    Ok(HttpResponse::Ok().json(json!({
        "order_id": order_id,
        "question": question,
        "answer": text,
        "status": t.status,
        "payment_status": t.payment_status,
        "eta_seconds": t.eta_seconds,
        "delay": delay_of(&facts),
        "answered_by": answered_by,
        "tools_used": tools_used,
    })))
}

/// Ops view: every active order with its delay reason, plus counts per reason.
#[get("/api/support/delays")]
pub async fn delays(auth: AuthUser, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    auth.require(&[Role::Admin])?;
    let report = delay_report(&state.db_conn_pool).await?;
    Ok(HttpResponse::Ok().json(report))
}

pub async fn delay_report(pool: &PgPool) -> Result<Value, AppError> {
    let now: f64 = sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM now())::float8").fetch_one(pool).await?;
    let orders: Vec<(Uuid, String, String, Option<Uuid>, f64)> = sqlx::query_as(
        "SELECT id, status, payment_status, rider_id, EXTRACT(EPOCH FROM created_at)::float8 FROM orders
         WHERE status NOT IN ('DELIVERED', 'CANCELLED') ORDER BY created_at LIMIT 500",
    )
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = orders.iter().map(|o| o.0).collect();
    let events: Vec<(Uuid, String, Option<String>, f64)> = sqlx::query_as(
        "SELECT order_id, status, note, EXTRACT(EPOCH FROM created_at)::float8 FROM order_events
         WHERE order_id = ANY($1) ORDER BY id",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;

    let mut summary = serde_json::Map::new();
    let mut rows = Vec::new();
    for (id, status, payment, rider, created) in orders {
        let mine: Vec<_> = events.iter().filter(|e| e.0 == id).map(|e| (e.1.clone(), e.2.clone(), e.3)).collect();
        let d = classify_delay(&status, &payment, rider.is_some(), &mine, created, now);
        if d.late {
            let n = summary.get(d.reason).and_then(Value::as_u64).unwrap_or(0);
            summary.insert(d.reason.to_string(), json!(n + 1));
        }
        rows.push(json!({ "order_id": id, "status": status, "late": d.late, "reason": d.reason, "minutes_in_stage": d.minutes_in_stage }));
    }
    Ok(json!({ "late_by_reason": summary, "orders": rows }))
}

pub fn routes(cfg: &mut web::ServiceConfig) {
    cfg.service(ask).service(delays);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, at: f64) -> (String, Option<String>, f64) {
        (kind.to_string(), None, at)
    }

    const T0: f64 = 1_000_000.0;
    const MIN: f64 = 60.0;

    #[test]
    fn delay_reasons_follow_the_stage() {
        let c = |status, pay, rider, events: &[(String, Option<String>, f64)], now| classify_delay(status, pay, rider, events, T0, now).reason;
        assert_eq!(c("PLACED", "PENDING", false, &[], T0 + 2.0 * MIN), "ON_TIME");
        assert_eq!(c("PLACED", "PENDING", false, &[], T0 + 6.0 * MIN), "PAYMENT_PENDING");
        let paid = [ev("PLACED", T0), ev("PAID", T0 + MIN)];
        assert_eq!(c("PLACED", "PAID", false, &paid, T0 + 12.0 * MIN), "RESTAURANT_NOT_ACCEPTING");
        let accepted = [ev("PLACED", T0), ev("ACCEPTED", T0 + MIN)];
        assert_eq!(c("ACCEPTED", "PAID", false, &accepted, T0 + 10.0 * MIN), "ON_TIME");
        assert_eq!(c("ACCEPTED", "PAID", false, &accepted, T0 + 25.0 * MIN), "RESTAURANT_SLOW");
        let ready = [ev("READY", T0)];
        assert_eq!(c("READY", "PAID", false, &ready, T0 + MIN), "ON_TIME");
        let no_rider = [ev("READY", T0), ev("NO_RIDER", T0 + 1.0)];
        assert_eq!(c("READY", "PAID", false, &no_rider, T0 + MIN), "NO_RIDER_AVAILABLE", "a NO_RIDER event is late at once");
        let assigned = [ev("READY", T0), ev("ASSIGNED", T0 + MIN)];
        assert_eq!(c("READY", "PAID", true, &assigned, T0 + 15.0 * MIN), "RIDER_SLOW_TO_PICKUP");
        let picked = [ev("PICKED_UP", T0)];
        assert_eq!(c("PICKED_UP", "PAID", true, &picked, T0 + 10.0 * MIN), "ON_TIME");
        assert_eq!(c("PICKED_UP", "PAID", true, &picked, T0 + 31.0 * MIN), "DELIVERY_SLOW");
        assert!(!classify_delay("DELIVERED", "PAID", true, &[ev("DELIVERED", T0)], T0, T0 + MIN).late);
    }

    fn facts(status: &str, pay: &str, rider: bool, eta: Option<i64>, events: Vec<(String, Option<String>, f64)>, now: f64) -> OrderFacts {
        OrderFacts {
            tracking: Tracking {
                order_id: Uuid::nil(), status: status.into(), payment_status: pay.into(),
                rider_id: rider.then(Uuid::nil), rider_location: None, distance_km: None, eta_seconds: eta,
            },
            created_at: T0, events, now,
        }
    }

    #[test]
    fn rules_answer_uses_only_real_facts() {
        let f = facts("PICKED_UP", "PAID", true, Some(250), vec![ev("PICKED_UP", T0)], T0 + MIN);
        assert_eq!(rules_answer("where is my order?", &f), "Your rider has picked up your food and is about 5 min away.");
        let f = facts("READY", "PAID", false, None, vec![ev("READY", T0), ev("NO_RIDER", T0)], T0 + MIN);
        let a = rules_answer("why is it late?", &f);
        assert!(a.contains("finding a rider") && a.contains("no rider is free"), "{a}");
        let f = facts("ACCEPTED", "PAID", false, None, vec![ev("ACCEPTED", T0)], T0 + MIN);
        assert!(rules_answer("why is it late?", &f).ends_with("It is not running late right now."));
    }

    #[test]
    fn tools_read_the_loaded_facts() {
        let f = facts("PICKED_UP", "PAID", true, Some(250), vec![ev("PLACED", T0), ev("PICKED_UP", T0 + MIN)], T0 + 2.0 * MIN);
        assert_eq!(run_tool("get_order_status", &f)["status"], "PICKED_UP");
        assert_eq!(run_tool("get_live_tracking", &f)["eta_seconds"], 250);
        assert_eq!(run_tool("get_order_timeline", &f).as_array().unwrap().len(), 2);
        assert_eq!(run_tool("classify_delay", &f)["reason"], "ON_TIME");
        assert!(run_tool("drop_tables", &f)["error"].is_string());
    }
}
