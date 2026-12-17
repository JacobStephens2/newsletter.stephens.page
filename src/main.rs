//! Multi-list newsletter service for Jacob Stephens' blogs (Rust/Axum).
//!
//! One service backs several blogs via a `list` key (default "stephens", also
//! "personal", "wire" and "games" for game announcements). Subscribers and sends are scoped per list; confirm/unsubscribe
//! links and all sends go through newsletter.stephens.page.
//!
//! Public: GET / (subscribe page), POST /subscribe, GET /confirm, GET|POST /unsubscribe, GET /health.
//! Admin (bearer NEWSLETTER_ADMIN_TOKEN): /admin/{subscribers,add,unsubscribe,delete,send,posts,sent,
//!   compose,preview,send_html} — all list-aware.
//! CLI: `newsletter send <slug> [--list <list>] [--force]`.
//!
//! The Resend key comes from env (RESEND_API_KEY, or SMTP_PASS via secret-env).

mod db;
mod mail;
mod send;

use axum::{
    extract::{DefaultBodyLimit, Form, Query, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rand::RngCore;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower_http::cors::CorsLayer;

pub struct Config {
    pub addr: String,
    pub db_path: String,
    pub public_url: String,
    pub resend_key: String,
    pub turnstile_secret: String,
    pub turnstile_sitekey: String,
    pub admin_token: String,
}

/// Per-list settings: which blog, sender identity, and where posts live.
pub struct ListCfg {
    pub key: &'static str,
    pub display: &'static str,
    pub from_email: &'static str,
    pub from_name: &'static str,
    pub blog_dir: &'static str,
    pub blog_url: &'static str,
    /// What subscribers receive, e.g. "new posts" (confirm email wording).
    pub what: &'static str,
    /// Where they subscribed, for the email footer.
    pub subscribed_at: &'static str,
    /// Back link on the confirm / unsubscribe pages.
    pub home_url: &'static str,
    pub home_label: &'static str,
    /// Shown on the confirm page.
    pub confirmed_blurb: &'static str,
}

/// Normalize an arbitrary list string to a known list key.
pub fn valid_list(list: &str) -> &'static str {
    match list {
        "personal" => "personal",
        "wire" => "wire",
        "games" => "games",
        _ => "stephens",
    }
}

pub fn list_cfg(list: &str) -> ListCfg {
    match valid_list(list) {
        "personal" => ListCfg {
            key: "personal",
            display: "Jacob Stephens (personal blog)",
            from_email: "jacob@stephens.page",
            from_name: "Jacob Stephens",
            blog_dir: "/var/www/blog.stephens.page/posts",
            blog_url: "https://jacobstephens.net/posts",
            what: "new posts",
            subscribed_at: "stephens.page/blog",
            home_url: "https://stephens.page/blog/",
            home_label: "Back to the blog",
            confirmed_blurb: BLOG_CONFIRMED,
        },
        "games" => ListCfg {
            key: "games",
            display: "Jacob Stephens’ Game Catalog",
            from_email: "jacob@stephens.page",
            from_name: "Jacob Stephens",
            blog_dir: "/var/www/games.stephens.page",
            blog_url: "https://games.stephens.page",
            what: "announcements about new games and major updates",
            subscribed_at: "games.stephens.page",
            home_url: "https://games.stephens.page/",
            home_label: "Back to the games",
            confirmed_blurb: "<p>Thanks for confirming. I’ll email you when I release a new game or make a major update to an existing one.</p><p>You can unsubscribe from any announcement.</p>",
        },
        "wire" => ListCfg {
            key: "wire",
            display: "Wire Report development updates",
            from_email: "jacob@stephens.page",
            from_name: "Jacob Stephens",
            blog_dir: "/var/www/wire.stephens.page/updates",
            blog_url: "https://wire.stephens.page/updates",
            what: "Wire Report updates",
            subscribed_at: "wire.stephens.page",
            home_url: "https://wire.stephens.page/",
            home_label: "Back to Wire Report",
            confirmed_blurb: "<p>Thanks for confirming. You'll get an occasional email about Wire Report, such as a playable build or a development update. Nothing else.</p>\
             <p>Every email includes a one-click unsubscribe link if you ever change your mind.</p>",
        },
        _ => ListCfg {
            key: "stephens",
            display: "Jacob Stephens' blog",
            from_email: "jacob@stephens.page",
            from_name: "Jacob Stephens",
            blog_dir: "/var/www/stephens.page/blog",
            blog_url: "https://stephens.page/blog",
            what: "new posts",
            subscribed_at: "stephens.page/blog",
            home_url: "https://stephens.page/blog/",
            home_label: "Back to the blog",
            confirmed_blurb: BLOG_CONFIRMED,
        },
    }
}

const BLOG_CONFIRMED: &str = "<p>Thanks for confirming. You'll get an email when I publish a new post - nothing else.</p>\
             <p>Every email includes a one-click unsubscribe link if you ever change your mind.</p>";

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<rusqlite::Connection>>,
    pub cfg: Arc<Config>,
    pub http: reqwest::Client,
    pub rl: Arc<Mutex<HashMap<String, Vec<i64>>>>,
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn token() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

fn valid_email(e: &str) -> bool {
    let e = e.trim();
    if e.contains(' ') || e.len() > 254 {
        return false;
    }
    match e.find('@') {
        Some(at) => {
            let (local, domain) = (&e[..at], &e[at + 1..]);
            !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        }
        None => false,
    }
}

fn client_ip(h: &HeaderMap) -> String {
    h.get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn hexish(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn turnstile_ok(http: &reqwest::Client, secret: &str, token: &str, ip: &str) -> bool {
    let params = [("secret", secret), ("response", token), ("remoteip", ip)];
    match http
        .post("https://challenges.cloudflare.com/turnstile/v0/siteverify")
        .form(&params)
        .send()
        .await
    {
        Ok(r) => {
            let j: serde_json::Value = r.json().await.unwrap_or_default();
            j.get("success").and_then(|v| v.as_bool()).unwrap_or(false)
        }
        Err(_) => false,
    }
}

fn rate_ok(state: &AppState, ip: &str) -> bool {
    let mut rl = state.rl.lock().unwrap();
    let n = now();
    let v = rl.entry(ip.to_string()).or_default();
    v.retain(|t| *t > n - 3600);
    if v.len() >= 5 {
        false
    } else {
        v.push(n);
        true
    }
}

fn jok(msg: &str) -> Response {
    (StatusCode::OK, Json(json!({"ok": true, "message": msg}))).into_response()
}

fn jerr(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({"ok": false, "message": msg}))).into_response()
}

fn admin_ok(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim);
    let x = headers.get("x-admin-token").and_then(|v| v.to_str().ok());
    bearer == Some(token) || x == Some(token)
}

// ---------- Public handlers ----------

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    list: String,
}

async fn index(State(state): State<AppState>, Query(q): Query<ListQuery>) -> Html<String> {
    let lc = list_cfg(&q.list);
    Html(mail::subscribe_page(&state.cfg.turnstile_sitekey, &lc))
}

#[derive(Deserialize)]
struct SubscribeForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    website_url: String,
    #[serde(default, rename = "cf-turnstile-response")]
    turnstile: String,
    #[serde(default)]
    list: String,
}

const GAMES_SIGNUP_REPLY: &str = "If you’re already subscribed, you’re all set. Otherwise, check your inbox to confirm.";

// Bind the catalog form to its list, even if the submitted list field is absent.
// A service without this route cannot accidentally put a player on the blog list.
async fn subscribe_games(state: State<AppState>, headers: HeaderMap, Form(mut form): Form<SubscribeForm>) -> Response {
    form.list = "games".into();
    subscribe(state, headers, Form(form)).await
}

async fn subscribe(State(state): State<AppState>, headers: HeaderMap, Form(form): Form<SubscribeForm>) -> Response {
    let ip = client_ip(&headers);
    let list = valid_list(&form.list);

    if !form.website_url.trim().is_empty() {
        return jok("Thanks! Please check your email to confirm.");
    }
    let email = form.email.trim().to_string();
    if email.is_empty() {
        return jerr(StatusCode::OK, "Please enter your email address.");
    }
    if !valid_email(&email) {
        return jerr(StatusCode::OK, "Please enter a valid email address.");
    }
    if !rate_ok(&state, &ip) {
        return jerr(StatusCode::TOO_MANY_REQUESTS, "Too many attempts from this connection. Please wait a bit and try again.");
    }
    if state.cfg.turnstile_secret.is_empty() {
        return jerr(StatusCode::INTERNAL_SERVER_ERROR, "The form is not fully configured yet. Please email jacob@stephens.page.");
    }
    if form.turnstile.is_empty() {
        return jerr(StatusCode::OK, "Please complete the verification challenge and try again.");
    }
    if !turnstile_ok(&state.http, &state.cfg.turnstile_secret, &form.turnstile, &ip).await {
        return jerr(StatusCode::OK, "Verification failed. Please try the challenge again.");
    }

    let confirm_token = token();
    {
        let conn = state.db.lock().unwrap();
        match db::find_by_email(&conn, &email, list) {
            Ok(Some((_, status))) if status == "confirmed" => {
                if list == "games" {
                    return jok(GAMES_SIGNUP_REPLY);
                }
                return jok("You're already subscribed - thanks for reading.");
            }
            Ok(Some((id, _))) => {
                if db::set_pending(&conn, id, &confirm_token, &ip).is_err() {
                    return jerr(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on our end. Please try again later.");
                }
            }
            Ok(None) => {
                if db::insert_pending(&conn, &email, &confirm_token, &token(), now(), &ip, list).is_err() {
                    return jerr(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on our end. Please try again later.");
                }
            }
            Err(e) => {
                tracing::error!("subscribe db error: {e}");
                return jerr(StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on our end. Please try again later.");
            }
        }
    }

    let lc = list_cfg(list);
    let confirm_url = format!("{}/confirm?token={}", state.cfg.public_url.trim_end_matches('/'), confirm_token);
    let (html, text) = mail::confirm_email(&confirm_url, lc.display, lc.what);
    let from = format!("{} <{}>", lc.from_name, lc.from_email);
    if let Err(e) = mail::send(&state.http, &state.cfg.resend_key, &from, &email,
        &format!("Confirm your subscription to {}", lc.display), &html, &text, &HashMap::new()).await
    {
        tracing::error!("confirm send failed: {e}");
        return jerr(StatusCode::BAD_GATEWAY, "We could not send the confirmation email. Please try again later.");
    }
    if list == "games" {
        return jok(GAMES_SIGNUP_REPLY);
    }
    jok("Almost there - check your email and click the confirmation link.")
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: String,
}

async fn confirm(State(state): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    let lc = list_cfg("");
    if !hexish(&q.token) {
        return (StatusCode::BAD_REQUEST, Html(mail::landing_page("Invalid link", "That link doesn't look right",
            "<p>The confirmation link is missing or malformed. Try subscribing again.</p>", &lc))).into_response();
    }
    let (res, lc) = {
        let conn = state.db.lock().unwrap();
        let list = db::list_for_confirm_token(&conn, &q.token).ok().flatten().unwrap_or_default();
        (db::confirm(&conn, &q.token, now()), list_cfg(&list))
    };
    match res {
        Ok(true) => Html(mail::landing_page("Subscription confirmed", "You're subscribed",
            lc.confirmed_blurb, &lc)).into_response(),
        Ok(false) if lc.key == "games" => Html(mail::landing_page("Confirmation expired", "This link has expired",
            "<p>To join the Games list, subscribe again from the catalog.</p>", &lc)).into_response(),
        Ok(false) => Html(mail::landing_page("Already confirmed", "You're all set",
            "<p>This link has already been used. If you've confirmed once, you're subscribed - nothing more to do.</p>", &lc)).into_response(),
        Err(e) => {
            tracing::error!("confirm error: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, Html(mail::landing_page("Something went wrong", "Something went wrong",
                "<p>We couldn't confirm your subscription just now. Please try the link again shortly.</p>", &lc))).into_response()
        }
    }
}

async fn unsubscribe_get(State(state): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    let lc = list_cfg("");
    if !hexish(&q.token) {
        return (StatusCode::BAD_REQUEST, Html(mail::landing_page("Invalid link", "That link doesn't look right",
            "<p>The unsubscribe link is missing or malformed. Email <a href=\"mailto:jacob@stephens.page\">jacob@stephens.page</a> and I'll remove you.</p>", &lc))).into_response();
    }
    let (outcome, lc) = {
        let conn = state.db.lock().unwrap();
        let list = db::list_for_unsubscribe_token(&conn, &q.token).ok().flatten().unwrap_or_default();
        (db::unsubscribe_by_token(&conn, &q.token, now()), list_cfg(&list))
    };
    match outcome {
        Ok(db::UnsubOutcome::NotFound) => Html(mail::landing_page("Not found", "We couldn't find that subscription",
            "<p>This link doesn't match anyone on the list. You may already be removed.</p>", &lc)).into_response(),
        Ok(_) if lc.key == "games" => Html(mail::landing_page("Unsubscribed", "You’ve left the Games list",
            "<p>You won’t get any more game announcements. Your other subscriptions haven’t changed.</p>", &lc)).into_response(),
        Ok(_) => Html(mail::landing_page("Unsubscribed", "You've been unsubscribed",
            "<p>You won't receive any more newsletter emails. Sorry to see you go - you're welcome back anytime.</p>", &lc)).into_response(),
        Err(e) => {
            tracing::error!("unsubscribe error: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, Html(mail::landing_page("Something went wrong", "Something went wrong",
                "<p>We couldn't process that just now. Please try again shortly.</p>", &lc))).into_response()
        }
    }
}

async fn unsubscribe_post(State(state): State<AppState>, Query(q): Query<TokenQuery>) -> Response {
    if hexish(&q.token) {
        let conn = state.db.lock().unwrap();
        let _ = db::unsubscribe_by_token(&conn, &q.token, now());
    }
    (StatusCode::OK, "OK").into_response()
}

// ---------- Admin handlers (all list-aware) ----------

async fn admin_data(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&q.list);
    let conn = state.db.lock().unwrap();
    let stats = match db::stats(&conn, list) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    };
    let subscribers = db::recent_subscribers(&conn, 1000, list).unwrap_or_default();
    let sends = db::recent_sends(&conn, 50, list).unwrap_or_default();
    Json(json!({"list": list, "stats": stats, "subscribers": subscribers, "sends": sends})).into_response()
}

#[derive(Deserialize)]
struct EmailBody {
    #[serde(default)]
    email: String,
    #[serde(default)]
    list: String,
}

async fn admin_add(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<EmailBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&body.list);
    let email = body.email.trim().to_string();
    if !valid_email(&email) {
        return jerr(StatusCode::BAD_REQUEST, "Please enter a valid email address.");
    }
    let outcome = {
        let conn = state.db.lock().unwrap();
        db::add_confirmed(&conn, &email, &token(), now(), list)
    };
    match outcome {
        Ok(db::AddOutcome::AlreadyConfirmed) => Json(json!({"ok": true, "message": format!("{email} is already subscribed.")})).into_response(),
        Ok(db::AddOutcome::Reactivated) => Json(json!({"ok": true, "message": format!("Re-added {email} as confirmed.")})).into_response(),
        Ok(db::AddOutcome::Added) => Json(json!({"ok": true, "message": format!("Added {email} as confirmed.")})).into_response(),
        Err(e) => {
            tracing::error!("admin add: {e}");
            jerr(StatusCode::INTERNAL_SERVER_ERROR, "Could not add subscriber.")
        }
    }
}

async fn admin_unsub(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<EmailBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&body.list);
    let n = {
        let conn = state.db.lock().unwrap();
        db::unsubscribe_by_email(&conn, body.email.trim(), now(), list).unwrap_or(0)
    };
    Json(json!({"ok": true, "affected": n})).into_response()
}

async fn admin_delete(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<EmailBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&body.list);
    let n = {
        let conn = state.db.lock().unwrap();
        db::delete_by_email(&conn, body.email.trim(), list).unwrap_or(0)
    };
    Json(json!({"ok": true, "affected": n})).into_response()
}

#[derive(Deserialize)]
struct SlugBody {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    list: String,
}

async fn admin_send(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<SlugBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&body.list).to_string();
    let slug = body.slug.trim().to_string();
    if slug.is_empty() {
        return jerr(StatusCode::BAD_REQUEST, "Missing slug.");
    }
    let st = state.clone();
    let force = body.force;
    let slug2 = slug.clone();
    let l2 = list.clone();
    tokio::spawn(async move {
        match send::send_post(&st, &l2, &slug2, force).await {
            Ok(r) => tracing::info!("send [{l2}] {slug2}: sent {}, failed {} of {}", r.sent, r.failed, r.recipients),
            Err(e) => tracing::error!("send [{l2}] {slug2} failed: {e}"),
        }
    });
    Json(json!({"ok": true, "started": true, "message": format!("Sending \"{slug}\" to confirmed subscribers.")})).into_response()
}

async fn admin_posts(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<ListQuery>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let lc = list_cfg(&q.list);
    let posts: Vec<_> = send::list_posts(&lc)
        .into_iter()
        .map(|(slug, title)| json!({"slug": slug, "title": title}))
        .collect();
    Json(json!({"posts": posts})).into_response()
}

#[derive(Deserialize)]
struct IdQuery {
    #[serde(default)]
    id: i64,
}

async fn admin_sent(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<IdQuery>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let html = {
        let conn = state.db.lock().unwrap();
        db::sent_html(&conn, q.id).ok().flatten()
    };
    match html {
        Some(h) => Html(h).into_response(),
        None => (StatusCode::NOT_FOUND, Html("<p style=\"font-family:sans-serif\">No stored copy of that email.</p>".to_string())).into_response(),
    }
}

#[derive(Deserialize)]
struct ComposeSeedBody {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    list: String,
}

async fn admin_compose(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<ComposeSeedBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let lc = list_cfg(&body.list);
    match send::read_post(&lc, &body.slug) {
        Ok((_slug, title, desc, post_url)) => {
            let seed = send::seed_body(&title, &desc, &post_url);
            Json(json!({"ok": true, "subject": title, "body_html": seed})).into_response()
        }
        Err(e) => jerr(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct PreviewBody {
    #[serde(default)]
    body_html: String,
    #[serde(default)]
    list: String,
}

async fn admin_preview(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<PreviewBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let unsub = format!("{}/unsubscribe?token=preview", state.cfg.public_url.trim_end_matches('/'));
    let (html, _text) = mail::wrap_custom(&body.body_html, &unsub, list_cfg(&body.list).subscribed_at);
    Html(html).into_response()
}

#[derive(Deserialize)]
struct SendHtmlBody {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    body_html: String,
    #[serde(default)]
    test_email: String,
    #[serde(default)]
    list: String,
}

async fn admin_send_html(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<SendHtmlBody>) -> Response {
    if !admin_ok(&headers, &state.cfg.admin_token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    let list = valid_list(&body.list).to_string();
    if body.subject.trim().is_empty() {
        return jerr(StatusCode::BAD_REQUEST, "Subject is required.");
    }
    if body.body_html.trim().is_empty() {
        return jerr(StatusCode::BAD_REQUEST, "The email body is empty.");
    }
    let test = body.test_email.trim().to_string();
    if !test.is_empty() {
        if !valid_email(&test) {
            return jerr(StatusCode::BAD_REQUEST, "Invalid test address.");
        }
        return match send::send_test(&state, &list, &body.subject, &body.body_html, &test).await {
            Ok(_) => Json(json!({"ok": true, "message": format!("Test email sent to {test}.")})).into_response(),
            Err(e) => jerr(StatusCode::BAD_GATEWAY, &format!("Test send failed: {e}")),
        };
    }
    let st = state.clone();
    let subject = body.subject.clone();
    let bh = body.body_html.clone();
    tokio::spawn(async move {
        match send::send_custom(&st, &list, &subject, &bh).await {
            Ok(r) => tracing::info!("compose send [{list}] '{}': sent {}, failed {} of {}", subject, r.sent, r.failed, r.recipients),
            Err(e) => tracing::error!("compose send failed: {e}"),
        }
    });
    Json(json!({"ok": true, "started": true, "message": "Sending to confirmed subscribers."})).into_response()
}

fn config_from_env() -> Config {
    let get = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let resend = std::env::var("RESEND_API_KEY").or_else(|_| std::env::var("SMTP_PASS")).unwrap_or_default();
    Config {
        addr: get("NEWSLETTER_ADDR", "127.0.0.1:3462"),
        db_path: get("NEWSLETTER_DB", "/var/lib/stephens-newsletter/newsletter.sqlite"),
        public_url: get("NEWSLETTER_PUBLIC_URL", "https://newsletter.stephens.page"),
        resend_key: resend,
        turnstile_secret: get("TURNSTILE_SECRET", ""),
        turnstile_sitekey: get("TURNSTILE_SITE_KEY", "0x4AAAAAADk4Vi9kg773i1pu"),
        admin_token: get("NEWSLETTER_ADMIN_TOKEN", ""),
    }
}

fn build_state(cfg: Config) -> anyhow::Result<AppState> {
    let conn = db::open(&cfg.db_path)?;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    Ok(AppState {
        db: Arc::new(Mutex::new(conn)),
        cfg: Arc::new(cfg),
        http,
        rl: Arc::new(Mutex::new(HashMap::new())),
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args: Vec<String> = std::env::args().collect();

    // CLI: `newsletter send <slug> [--list <list>] [--force]`
    if args.get(1).map(String::as_str) == Some("send") {
        let cfg = config_from_env();
        let mut list = "stephens".to_string();
        let mut slug: Option<String> = None;
        let mut force = false;
        let mut it = args.iter().skip(2).peekable();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--force" => force = true,
                "--list" => {
                    if let Some(v) = it.next() {
                        list = valid_list(v).to_string();
                    }
                }
                s if !s.starts_with("--") => {
                    if slug.is_none() {
                        slug = Some(s.to_string());
                    }
                }
                _ => {}
            }
        }
        let Some(slug) = slug else {
            eprintln!("usage: newsletter send <slug> [--list stephens|personal|wire] [--force]");
            std::process::exit(2);
        };
        let state = build_state(cfg)?;
        match send::send_post(&state, &list, &slug, force).await {
            Ok(r) => {
                println!("List: {list}\nSubject: {}\nRecipients: {}\nSent {}, failed {}.", r.subject, r.recipients, r.sent, r.failed);
                std::process::exit(if r.failed > 0 { 1 } else { 0 });
            }
            Err(e) => {
                eprintln!("send failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let cfg = config_from_env();
    let addr = cfg.addr.clone();
    if cfg.resend_key.is_empty() {
        tracing::warn!("no RESEND_API_KEY/SMTP_PASS in env - email sending will fail");
    }
    if cfg.admin_token.is_empty() {
        tracing::warn!("no NEWSLETTER_ADMIN_TOKEN - admin API is disabled");
    }
    let state = build_state(cfg)?;

    let cors = CorsLayer::new()
        .allow_origin([
            "https://stephens.page".parse::<HeaderValue>().unwrap(),
            "https://jacobstephens.net".parse::<HeaderValue>().unwrap(),
            "https://blog.stephens.page".parse::<HeaderValue>().unwrap(),
            "https://wire.stephens.page".parse::<HeaderValue>().unwrap(),
            "https://games.stephens.page".parse::<HeaderValue>().unwrap(),
        ])
        .allow_methods([Method::GET, Method::POST]);

    let app = Router::new()
        .route("/", get(index))
        .route("/health", get(|| async { "ok" }))
        .route("/subscribe", post(subscribe))
        .route("/games/subscribe", post(subscribe_games))
        .route("/confirm", get(confirm))
        .route("/unsubscribe", get(unsubscribe_get).post(unsubscribe_post))
        .route("/admin/subscribers", get(admin_data))
        .route("/admin/unsubscribe", post(admin_unsub))
        .route("/admin/delete", post(admin_delete))
        .route("/admin/send", post(admin_send))
        .route("/admin/add", post(admin_add))
        .route("/admin/posts", get(admin_posts))
        .route("/admin/sent", get(admin_sent))
        .route("/admin/compose", post(admin_compose))
        .route("/admin/preview", post(admin_preview))
        .route("/admin/send_html", post(admin_send_html))
        .layer(DefaultBodyLimit::max(512 * 1024))
        .layer(cors)
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("newsletter service listening on {addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_subscription_and_confirmation_are_for_the_catalog() {
        let games = list_cfg("games");
        assert_eq!(games.key, "games");
        let page = mail::subscribe_page("public-test-key", &games);
        assert!(page.contains(r#"name="list" value="games""#));
        assert!(page.contains("major update"));
        assert!(page.contains("https://games.stephens.page/"));
        assert!(!page.contains("new posts"));
        let (html, text) = mail::confirm_email("https://example.com/confirm", games.display, games.what);
        for body in [html, text] {
            assert!(body.contains("new games and major updates"));
        }
        assert_eq!(list_cfg("").key, "stephens");
        assert!(mail::subscribe_page("key", &list_cfg("")).contains("Get new posts by email"));
        assert_eq!(list_cfg("wire").key, "wire");
    }

    #[test]
    fn opting_in_and_out_only_affects_the_selected_list() -> anyhow::Result<()> {
        let conn = db::open(":memory:")?;
        let email = "player@example.invalid";
        db::add_confirmed(&conn, email, "blog-out", 1, "stephens")?;
        db::insert_pending(&conn, email, "in", "out", 2, "local", "games")?;
        assert!(db::confirmed_recipients(&conn, "games")?.is_empty());
        assert_eq!(db::list_for_confirm_token(&conn, "in")?.as_deref(), Some("games"));
        assert!(db::confirm(&conn, "in", 3)?);
        assert!(!db::confirm(&conn, "in", 4)?);
        assert_eq!(db::confirmed_recipients(&conn, "games")?.len(), 1);
        db::unsubscribe_by_token(&conn, "out", 5)?;
        assert!(db::confirmed_recipients(&conn, "games")?.is_empty());
        assert_eq!(db::confirmed_recipients(&conn, "stephens")?.len(), 1);
        let (id, _) = db::find_by_email(&conn, "PLAYER@example.invalid", "games")?.unwrap();
        db::set_pending(&conn, id, "again", "local")?;
        db::unsubscribe_by_token(&conn, "out", 6)?;
        assert!(!db::confirm(&conn, "again", 7)?);
        Ok(())
    }
}
