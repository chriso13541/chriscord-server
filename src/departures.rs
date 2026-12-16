//! Who's left the server: members who left by themselves, and those who
//! were kicked or banned. A member's row goes when they go (admin.rs
//! remove_member), so this keeps a note of them — until they join again.
//!
//!   POST /api/leave      leave this server (signed out everywhere, membership gone)
//!   GET  /api/departed   who's left, newest first (any member can look)
//!
//! A kick's reason isn't shown here, and kicks and bans both show as
//! "removed": the list says someone's gone, not why.

use axum::{extract::State, http::{HeaderMap, StatusCode}, Json};
use sqlx::{Row, SqlitePool};
use std::sync::Arc;

use crate::{db, state::AppState};

type ApiErr = (StatusCode, Json<serde_json::Value>);

fn err(code: StatusCode, msg: &str) -> ApiErr { (code, Json(serde_json::json!({ "error": msg }))) }
fn dberr() -> ApiErr { err(StatusCode::INTERNAL_SERVER_ERROR, "DB error") }

/// How many are kept (the oldest go first).
const KEEP: i64 = 500;

pub async fn init(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS departures (
            public_key TEXT PRIMARY KEY,
            username   TEXT NOT NULL,
            how        TEXT NOT NULL,       -- left | kicked | banned
            left_at    TEXT NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Notes that public_key (going by username) has gone: "left", "kicked" or
/// "banned".
pub async fn record(pool: &SqlitePool, public_key: &str, username: &str, how: &str) {
    let _ = sqlx::query("INSERT OR REPLACE INTO departures (public_key, username, how, left_at) VALUES (?, ?, ?, ?)")
        .bind(public_key).bind(username).bind(how).bind(chrono::Utc::now().to_rfc3339())
        .execute(pool).await;
    let _ = sqlx::query("DELETE FROM departures WHERE public_key NOT IN
                         (SELECT public_key FROM departures ORDER BY left_at DESC LIMIT ?)")
        .bind(KEEP).execute(pool).await;
}

/// They're back (joined again): off the list.
pub async fn forget(pool: &SqlitePool, public_key: &str) {
    let _ = sqlx::query("DELETE FROM departures WHERE public_key = ?").bind(public_key).execute(pool).await;
}

fn session_token(h: &HeaderMap) -> &str { h.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("") }

async fn me(headers: &HeaderMap, s: &Arc<AppState>) -> Result<String, ApiErr> {
    db::verify_token(&s.pool, session_token(headers)).await.map_err(|_| dberr())?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "Unauthorized"))
}

/// POST /api/leave — you leave: like being kicked, without the kick. Your
/// sessions end, you're out of any call and off the member list, the
/// channel keys move on without you, and you can come back by joining
/// again (with the join key or an invite, if one's needed).
pub async fn leave(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let username = me(&headers, &s).await?;
    if crate::admin::owner_username(&s.pool).await.as_deref() == Some(username.as_str()) {
        return Err(err(StatusCode::BAD_REQUEST,
            "You own this server — give the crown to someone else in the admin panel before leaving"));
    }
    if crate::bots::is_bot(&s.pool, &username).await || crate::plugins::is_plugin_user(&s.pool, &username).await {
        return Err(err(StatusCode::BAD_REQUEST, "Bots and plugins are removed by whoever added them"));
    }
    crate::admin::remove_member(&s, &username, crate::admin::Removal::Left, "").await?;
    // "<name> left the server." in the welcome channel, like the join one.
    crate::messages::post_leave_message(&s, &username).await;
    tracing::info!("{username} left the server");
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// GET /api/departed — who's left, newest first: [{username, fingerprint,
/// how: "left" | "removed", left_at}].
pub async fn list(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    me(&headers, &s).await?;
    let rows = sqlx::query("SELECT public_key, username, how, left_at FROM departures ORDER BY left_at DESC LIMIT ?")
        .bind(KEEP).fetch_all(&s.pool).await.map_err(|_| dberr())?;
    Ok(Json(serde_json::json!(rows.iter().map(|r| {
        let pk: String = r.get("public_key");
        let how: String = r.get("how");
        serde_json::json!({
            "username": r.get::<String, _>("username"),
            "fingerprint": pk.get(..32).unwrap_or(&pk),
            "how": if how == "left" { "left" } else { "removed" },
            "left_at": r.get::<String, _>("left_at"),
        })
    }).collect::<Vec<_>>())))
}
