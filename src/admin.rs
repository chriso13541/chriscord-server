use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Html,
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::sync::Arc;

use crate::{db, state::AppState};

// Embed the admin HTML at compile time — no extra files needed at runtime.
const ADMIN_HTML: &str = include_str!("admin.html");

// ── Types ─────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct AdminInfo {
    pub server_key:        String,
    pub server_name:       String,
    pub description:       String,
    pub max_upload_mb:     u64,
    pub owner_username:    Option<String>,
    pub banner_updated_at: i64,
    pub icon_updated_at:   i64,
    /// Where "… joined the server." messages go: a board id, "" = the first
    /// text channel (default), or "off".
    pub join_channel:      String,
    /// The most bots the server takes (bots.rs).
    pub bot_cap:           i64,
    /// Which commit this server was built from (build_info.rs).
    pub build:             crate::build_info::BuildInfo,
}

#[derive(Deserialize)]
pub struct UpdateSettingsReq {
    pub server_name:   Option<String>,
    pub server_key:    Option<String>,
    pub description:   Option<String>,
    pub max_upload_mb: Option<u64>,
    pub join_channel:  Option<String>,
    pub bot_cap:       Option<i64>,
}

/// Upload size limit bounds for the setting (MB). 0 means unlimited.
pub const MIN_UPLOAD_MB: u64 = 0;
pub const MAX_UPLOAD_MB: u64 = 4096;
pub const DEFAULT_UPLOAD_MB: u64 = 500;
pub const MAX_DESCRIPTION_CHARS: usize = 300;

/// The configured per-file upload limit in MB, as set in the admin panel
/// (0 = unlimited).
pub async fn upload_limit_mb(pool: &sqlx::SqlitePool) -> u64 {
    db::get_config(pool, "max_upload_mb").await.ok().flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_UPLOAD_MB)
        .clamp(MIN_UPLOAD_MB, MAX_UPLOAD_MB)
}

/// The per-file upload limit in bytes — u64::MAX when unlimited, so the
/// size check in files.rs never trips.
pub async fn upload_limit_bytes(pool: &sqlx::SqlitePool) -> u64 {
    match upload_limit_mb(pool).await {
        0 => u64::MAX,
        mb => mb * 1024 * 1024,
    }
}

/// The member shown with the crown, if one has been chosen.
pub async fn owner_username(pool: &sqlx::SqlitePool) -> Option<String> {
    db::get_config(pool, "owner_username").await.ok().flatten().filter(|u| !u.is_empty())
}

pub async fn icon_updated_at(pool: &sqlx::SqlitePool) -> i64 {
    db::get_config(pool, "icon_updated_at").await.ok().flatten()
        .and_then(|v| v.parse().ok()).unwrap_or(0)
}

pub async fn banner_updated_at(pool: &sqlx::SqlitePool) -> i64 {
    db::get_config(pool, "banner_updated_at").await.ok().flatten()
        .and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// Tells every connected client to refetch the server's name/banner/etc.
/// Tells everyone connected that the server's look changed, and what:
/// "settings" (name, description, join messages and the rest), "icon",
/// "banner" or "theme". Apps re-read only that (older apps ignore the list
/// and re-read everything), and bundle a burst of these into one refresh.
pub(crate) fn broadcast_server_updated(s: &AppState, changed: &[&str]) {
    let _ = s.tx.send(serde_json::json!({ "type": "server_updated", "changed": changed }).to_string());
}

#[derive(Deserialize)]
pub struct CreateRoomReq {
    pub name:       String,
    pub is_private: Option<bool>,
    pub room_type:  Option<String>, // "text" or "voice"; defaults to "text"
}

#[derive(Deserialize)]
pub struct CreateBoardReq {
    pub room_id: String,
    pub name:    String,
}

pub(crate) type ApiErr = (StatusCode, Json<serde_json::Value>);

fn unauth() -> ApiErr {
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "Invalid owner key" })))
}

fn bad(msg: &str) -> ApiErr {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": msg })))
}

fn dberr() -> ApiErr {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": "DB error" })))
}

fn owner_key_from(h: &HeaderMap) -> &str {
    h.get("X-Owner-Key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Every /api/admin route requires the owner key (printed in the server's
/// console at startup). Compared in constant time so response timing can't
/// be used to guess it a character at a time.
pub(crate) fn check_owner(h: &HeaderMap, state: &AppState) -> Result<(), ApiErr> {
    let given = owner_key_from(h).as_bytes();
    let want = state.owner_key.as_bytes();
    let mut diff = (given.len() ^ want.len()) as u8;
    for (i, b) in want.iter().enumerate() {
        diff |= b ^ given.get(i).copied().unwrap_or(0);
    }
    if !want.is_empty() && diff == 0 { Ok(()) } else { Err(unauth()) }
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// GET /admin — serves the embedded admin HTML page.
pub async fn admin_ui() -> Html<&'static str> {
    Html(ADMIN_HTML)
}

/// GET /api/admin/info — the server's settings, for the admin panel.
/// Requires the owner key. (It used to require nothing and returned the
/// owner key itself, which let anyone who could reach port 7070 take over
/// the server — the admin page now asks for the key instead.)
pub async fn get_admin_info(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<AdminInfo>, ApiErr> {
    check_owner(&headers, &s)?;
    let server_key = db::get_config(&s.pool, "server_key").await.unwrap_or(None).unwrap_or_default();
    let server_name = db::get_config(&s.pool, "server_name").await.unwrap_or(None)
        .unwrap_or_else(|| "Chriscord Server".to_string());
    let description = db::get_config(&s.pool, "server_description").await.unwrap_or(None).unwrap_or_default();
    Ok(Json(AdminInfo {
        server_key,
        server_name,
        description,
        max_upload_mb: upload_limit_mb(&s.pool).await,
        owner_username: owner_username(&s.pool).await,
        banner_updated_at: banner_updated_at(&s.pool).await,
        icon_updated_at: icon_updated_at(&s.pool).await,
        join_channel: db::get_config(&s.pool, "join_channel").await.unwrap_or(None).unwrap_or_default(),
        bot_cap: crate::bots::cap(&s.pool).await,
        build: crate::build_info::get(),
    }))
}

/// POST /api/admin/settings — update server name and/or join key.
pub async fn update_settings(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(body): Json<UpdateSettingsReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;

    apply_public_settings(&s, body.server_name.as_deref(), body.description.as_deref(), body.join_channel.as_deref()).await?;
    if let Some(key) = body.server_key {
        db::set_config(&s.pool, "server_key", &key.trim().to_string())
            .await
            .map_err(|_| dberr())?;
    }
    if let Some(mb) = body.max_upload_mb { set_upload_limit(&s, mb).await?; }
    if let Some(cap) = body.bot_cap {
        if !(0..=crate::bots::MAX_CAP).contains(&cap) {
            return Err(bad(&format!("The bot limit is 0 to {}", crate::bots::MAX_CAP)));
        }
        db::set_config(&s.pool, "bot_cap", &cap.to_string()).await.map_err(|_| dberr())?;
    }
    broadcast_server_updated(&s, &["settings"]);

    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Shared with manage.rs. The caller broadcasts.
pub(crate) async fn set_upload_limit(s: &AppState, mb: u64) -> Result<(), ApiErr> {
    if !(MIN_UPLOAD_MB..=MAX_UPLOAD_MB).contains(&mb) {
        return Err(bad(&format!("Upload limit must be between 1 and {MAX_UPLOAD_MB} MB, or 0 for unlimited")));
    }
    db::set_config(&s.pool, "max_upload_mb", &mb.to_string()).await.map_err(|_| dberr())
}

pub const MAX_SERVER_NAME_CHARS: usize = 64;

/// The settings members with Manage Server can change too (manage.rs):
/// name, description and where join messages go. Checked before anything
/// is saved, so a bad value changes nothing. The caller broadcasts.
pub(crate) async fn apply_public_settings(
    s: &AppState,
    name: Option<&str>,
    description: Option<&str>,
    join_channel: Option<&str>,
) -> Result<(), ApiErr> {
    let name = name.map(str::trim).filter(|n| !n.is_empty());
    if name.is_some_and(|n| n.chars().count() > MAX_SERVER_NAME_CHARS) {
        return Err(bad(&format!("The server name is limited to {MAX_SERVER_NAME_CHARS} characters")));
    }
    let description = description.map(str::trim);
    if description.is_some_and(|d| d.chars().count() > MAX_DESCRIPTION_CHARS) {
        return Err(bad(&format!("Description is limited to {MAX_DESCRIPTION_CHARS} characters")));
    }
    let join_channel = join_channel.map(str::trim);
    if let Some(ch) = join_channel.filter(|c| !c.is_empty() && *c != "off") {
        let text = sqlx::query("SELECT 1 FROM boards b JOIN rooms r ON r.id = b.room_id WHERE b.id = ? AND r.room_type = 'text'")
            .bind(ch).fetch_optional(&s.pool).await.map_err(|_| dberr())?.is_some();
        if !text { return Err(bad("Join messages have to go to a text channel")); }
    }
    if let Some(n) = name { db::set_config(&s.pool, "server_name", n).await.map_err(|_| dberr())?; }
    if let Some(d) = description { db::set_config(&s.pool, "server_description", d).await.map_err(|_| dberr())?; }
    if let Some(c) = join_channel { db::set_config(&s.pool, "join_channel", c).await.map_err(|_| dberr())?; }
    Ok(())
}

/// POST /api/admin/rooms — create a new room.
pub async fn create_room(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(body): Json<CreateRoomReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let (id, name, room_type) = new_room(&s, &body.name, body.room_type.as_deref(), body.is_private.unwrap_or(false), &[]).await?;
    Ok(Json(serde_json::json!({ "id": id, "name": name, "room_type": room_type })))
}

pub const MAX_CHANNEL_NAME_CHARS: usize = 64;

pub(crate) fn clean_channel_name(name: &str, what: &str) -> Result<String, ApiErr> {
    let name = name.trim();
    if name.is_empty() { return Err(bad(&format!("{what} name is required"))); }
    if name.chars().count() > MAX_CHANNEL_NAME_CHARS {
        return Err(bad(&format!("{what} names are limited to {MAX_CHANNEL_NAME_CHARS} characters")));
    }
    Ok(name.to_string())
}

/// Makes a category (shared with manage.rs). Private with `role_ids`: only
/// those roles (and Administrators) see it.
pub(crate) async fn new_room(
    s: &AppState, name: &str, room_type: Option<&str>, is_private: bool, role_ids: &[String],
) -> Result<(String, String, &'static str), ApiErr> {
    let name = clean_channel_name(name, "Category")?;
    let room_type = match room_type {
        None | Some("text")  => "text",
        Some("voice")        => "voice",
        Some(_)              => return Err(bad("room_type must be 'text' or 'voice'")),
    };

    let id         = uuid::Uuid::now_v7().to_string();
    let now        = chrono::Utc::now().to_rfc3339();
    let mut tx     = s.pool.begin().await.map_err(|_| dberr())?;

    sqlx::query(
        "INSERT INTO rooms (id, name, is_private, room_type, created_at, position) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(is_private as i64)
    .bind(room_type)
    .bind(&now)
    .bind(crate::layout::next_room_position(&s.pool).await)
    .execute(&mut *tx)
    .await
    .map_err(|_| dberr())?;
    for rid in role_ids.iter().filter(|_| is_private) {
        sqlx::query("INSERT OR IGNORE INTO channel_roles (target_id, role_id) VALUES (?, ?)")
            .bind(&id).bind(rid).execute(&mut *tx).await.map_err(|_| dberr())?;
    }
    tx.commit().await.map_err(|_| dberr())?;

    let _ = s.tx.send(serde_json::json!({ "type": "rooms_updated" }).to_string());
    Ok((id, name, room_type))
}

#[derive(Deserialize)]
pub struct RenameReq { pub name: String }

/// PATCH /api/admin/rooms/:id {name} — rename a category.
pub async fn rename_room(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>, Json(b): Json<RenameReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    set_name(&s, "rooms", &id, &b.name).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// PATCH /api/admin/boards/:id {name} — rename a channel.
pub async fn rename_board(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>, Json(b): Json<RenameReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    set_name(&s, "boards", &id, &b.name).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Renames a category ("rooms") or channel ("boards") — shared with manage.rs.
pub(crate) async fn set_name(s: &AppState, table: &str, id: &str, name: &str) -> Result<(), ApiErr> {
    let (table, what) = match table { "rooms" => ("rooms", "Category"), _ => ("boards", "Channel") };
    let name = clean_channel_name(name, what)?;
    let sql = format!("UPDATE {table} SET name = ? WHERE id = ?"); // one of two fixed names
    let n = sqlx::query(&sql).bind(&name).bind(id).execute(&s.pool).await.map_err(|_| dberr())?.rows_affected();
    if n == 0 { return Err((StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": format!("{what} not found") })))); }
    let _ = s.tx.send(serde_json::json!({ "type": "rooms_updated" }).to_string());
    Ok(())
}

/// GET /api/admin/rooms — list all rooms, authenticated by owner key.
/// Used by the admin UI (which has no session token).
pub async fn list_rooms_admin(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;

    let rows = sqlx::query("SELECT id, name, is_private, room_type FROM rooms ORDER BY position, created_at")
        .fetch_all(&s.pool)
        .await
        .map_err(|_| dberr())?;

    let rooms: Vec<_> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id":         r.get::<String, _>("id"),
                "name":       r.get::<String, _>("name"),
                "is_private": r.get::<i64, _>("is_private") != 0,
                "room_type":  r.get::<String, _>("room_type"),
            })
        })
        .collect();

    Ok(Json(serde_json::json!(rooms)))
}

/// DELETE /api/admin/rooms/:id — delete a room and all its boards/messages.
pub async fn delete_room(
    headers: HeaderMap,
    Path(id): Path<String>,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    remove_room(&s, &id).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Deletes a category, its channels and their messages (shared with manage.rs).
pub(crate) async fn remove_room(s: &AppState, id: &str) -> Result<(), ApiErr> {
    let id = id.to_string();
    // Get all board IDs for this room so we can delete their messages
    let board_ids: Vec<String> = sqlx::query("SELECT id FROM boards WHERE room_id = ?")
        .bind(&id)
        .fetch_all(&s.pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.get("id"))
        .collect();

    for bid in &board_ids {
        sqlx::query("DELETE FROM messages WHERE board_id = ?").bind(bid).execute(&s.pool).await.ok();
        crate::search_sync::note(&s.pool, crate::search_sync::Change::BoardGone { board: bid }).await;
    }
    sqlx::query("DELETE FROM boards WHERE room_id = ?").bind(&id).execute(&s.pool).await.ok();
    sqlx::query("DELETE FROM rooms WHERE id = ?").bind(&id).execute(&s.pool).await.ok();
    // (Its own and its channels' role lists go too.)
    for target in board_ids.iter().chain(std::iter::once(&id)) {
        sqlx::query("DELETE FROM channel_roles WHERE target_id = ?").bind(target).execute(&s.pool).await.ok();
    }

    let _ = s.tx.send(serde_json::json!({ "type": "rooms_updated" }).to_string());
    Ok(())
}

/// POST /api/admin/boards — create a board inside a room.
pub async fn create_board(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(body): Json<CreateBoardReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let (id, name) = new_board(&s, &body.room_id, &body.name, false, &[]).await?;
    Ok(Json(serde_json::json!({ "id": id, "name": name })))
}

/// Makes a channel in a category (shared with manage.rs).
pub(crate) async fn new_board(
    s: &AppState, room_id: &str, name: &str, is_private: bool, role_ids: &[String],
) -> Result<(String, String), ApiErr> {
    let name = clean_channel_name(name, "Channel")?;

    // Verify the room exists
    let exists = sqlx::query("SELECT 1 FROM rooms WHERE id = ?")
        .bind(room_id)
        .fetch_optional(&s.pool)
        .await
        .map_err(|_| dberr())?
        .is_some();

    if !exists {
        return Err(bad("Room not found"));
    }

    let id  = uuid::Uuid::now_v7().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = s.pool.begin().await.map_err(|_| dberr())?;

    sqlx::query(
        "INSERT INTO boards (id, room_id, name, created_at, position, is_private) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(room_id)
    .bind(&name)
    .bind(&now)
    .bind(crate::layout::next_board_position(&s.pool, room_id).await)
    .bind(is_private as i64)
    .execute(&mut *tx)
    .await
    .map_err(|_| dberr())?;
    for rid in role_ids.iter().filter(|_| is_private) {
        sqlx::query("INSERT OR IGNORE INTO channel_roles (target_id, role_id) VALUES (?, ?)")
            .bind(&id).bind(rid).execute(&mut *tx).await.map_err(|_| dberr())?;
    }
    tx.commit().await.map_err(|_| dberr())?;

    let _ = s.tx.send(serde_json::json!({ "type": "rooms_updated" }).to_string());
    Ok((id, name))
}

/// DELETE /api/admin/boards/:id — delete a board and its messages.
pub async fn delete_board(
    headers: HeaderMap,
    Path(id): Path<String>,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    remove_board(&s, &id).await;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Deletes a channel and its messages (shared with manage.rs).
pub(crate) async fn remove_board(s: &AppState, id: &str) {
    sqlx::query("DELETE FROM messages WHERE board_id = ?").bind(id).execute(&s.pool).await.ok();
    crate::search_sync::note(&s.pool, crate::search_sync::Change::BoardGone { board: id }).await;
    sqlx::query("DELETE FROM boards WHERE id = ?").bind(id).execute(&s.pool).await.ok();
    sqlx::query("DELETE FROM channel_roles WHERE target_id = ?").bind(id).execute(&s.pool).await.ok();

    let _ = s.tx.send(serde_json::json!({ "type": "rooms_updated" }).to_string());
}

// ── Server banner ─────────────────────────────────────────────────────────────

const BANNER_MAX_BYTES: usize = 8 << 20;

// ── Storage ─────────────────────────────────────────────────────────────────

/// Total size and number of files under a directory (0 if it doesn't exist).
fn dir_usage(path: &std::path::Path) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() { stack.push(e.path()); } else { bytes += meta.len(); files += 1; }
        }
    }
    (bytes, files)
}

/// Size and free space of the disk the server runs from, via `df` (POSIX,
/// so Linux/macOS/BSD). None if that isn't available.
fn disk_usage() -> Option<(u64, u64)> {
    let out = std::process::Command::new("df").args(["-Pk", "."]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    let total: u64 = cols.get(1)?.parse().ok()?;
    let avail: u64 = cols.get(3)?.parse().ok()?;
    Some((total * 1024, avail * 1024))
}

/// GET /api/admin/storage — what the server's files take up, by kind, and
/// how full the disk is.
pub async fn storage(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    Ok(Json(storage_used().await?))
}

/// Shared with manage.rs.
pub(crate) async fn storage_used() -> Result<serde_json::Value, ApiErr> {
    tokio::task::spawn_blocking(|| {
        let (up_b, up_n) = dir_usage(std::path::Path::new("./uploads"));
        let (pf_b, pf_n) = dir_usage(std::path::Path::new("./pfps"));
        let (as_b, as_n) = dir_usage(std::path::Path::new("./server_assets"));
        let db_b: u64 = ["./chriscord.db", "./chriscord.db-wal", "./chriscord.db-shm"].iter()
            .filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let disk = disk_usage().map(|(total, free)| serde_json::json!({ "total": total, "free": free }));
        serde_json::json!({
            "uploads":  { "bytes": up_b, "files": up_n },
            "profiles": { "bytes": pf_b, "files": pf_n },
            "assets":   { "bytes": as_b, "files": as_n },
            "database": { "bytes": db_b },
            "total": up_b + pf_b + as_b + db_b,
            "disk": disk,
        })
    }).await.map_err(|_| dberr())
}

fn server_assets_dir() -> std::path::PathBuf {
    let dir = std::path::PathBuf::from("./server_assets");
    let _ = std::fs::create_dir_all(&dir);
    dir
}
fn banner_path() -> std::path::PathBuf { server_assets_dir().join("banner") }

/// POST /api/admin/banner — raw PNG/JPEG bytes as the request body.
pub async fn upload_banner(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let now = save_banner(&s, &body).await?;
    Ok(Json(serde_json::json!({ "ok": true, "banner_updated_at": now })))
}

/// Shared with manage.rs.
pub(crate) async fn save_banner(s: &AppState, body: &[u8]) -> Result<i64, ApiErr> {
    if body.len() > BANNER_MAX_BYTES {
        return Err(bad("Banner must be 8 MB or smaller"));
    }
    if !crate::pfp::is_profile_image(&body) {
        return Err(bad("Banner must be a PNG, JPEG, GIF, WebP, BMP or AVIF image"));
    }
    tokio::fs::write(banner_path(), body).await.map_err(|_| bad("Could not save the banner"))?;
    let now = chrono::Utc::now().timestamp_millis();
    db::set_config(&s.pool, "banner_updated_at", &now.to_string()).await.map_err(|_| dberr())?;
    broadcast_server_updated(s, &["banner"]);
    Ok(now)
}

/// DELETE /api/admin/banner — back to no banner.
pub async fn delete_banner(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    clear_banner(&s).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub(crate) async fn clear_banner(s: &AppState) -> Result<(), ApiErr> {
    let _ = tokio::fs::remove_file(banner_path()).await;
    db::set_config(&s.pool, "banner_updated_at", "0").await.map_err(|_| dberr())?;
    broadcast_server_updated(s, &["banner"]);
    Ok(())
}

/// GET /api/server/banner — the banner image, for members (session
/// token) and the admin panel (owner key). 404 if there isn't one.
pub async fn serve_banner(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let is_admin = check_owner(&headers, &s).is_ok();
    let token = headers.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !is_admin && db::verify_token(&s.pool, token).await.ok().flatten().is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match tokio::fs::read(banner_path()).await {
        Ok(data) => (
            [(axum::http::header::CONTENT_TYPE, crate::pfp::image_mime(&data).unwrap_or("application/octet-stream"))],
            data,
        ).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ── Server icon ───────────────────────────────────────────────────────────────
//
// The picture shown for this server on the client's server list (instead
// of a coloured letter). The admin panel crops it square and scales it to
// 256×256 before uploading, so it's small; it's public (like /api/info),
// because the server list shows it before you've joined.

// Static icons arrive as a small 256×256 crop; animated ones are uploaded
// as-is (cropping would flatten them), so allow room for a GIF.
const ICON_MAX_BYTES: usize = 8 << 20;
fn icon_path() -> std::path::PathBuf { server_assets_dir().join("icon") }

/// POST /api/admin/icon — raw PNG/JPEG bytes as the request body.
pub async fn upload_icon(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let now = save_icon(&s, &body).await?;
    Ok(Json(serde_json::json!({ "ok": true, "icon_updated_at": now })))
}

/// Shared with manage.rs.
pub(crate) async fn save_icon(s: &AppState, body: &[u8]) -> Result<i64, ApiErr> {
    if body.len() > ICON_MAX_BYTES {
        return Err(bad("Server icon must be 8 MB or smaller"));
    }
    if !crate::pfp::is_profile_image(&body) {
        return Err(bad("Server icon must be a PNG, JPEG, GIF, WebP, BMP or AVIF image"));
    }
    tokio::fs::write(icon_path(), body).await.map_err(|_| bad("Could not save the icon"))?;
    let now = chrono::Utc::now().timestamp_millis();
    db::set_config(&s.pool, "icon_updated_at", &now.to_string()).await.map_err(|_| dberr())?;
    broadcast_server_updated(s, &["icon"]);
    Ok(now)
}

/// DELETE /api/admin/icon — back to the coloured letter.
pub async fn delete_icon(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    clear_icon(&s).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub(crate) async fn clear_icon(s: &AppState) -> Result<(), ApiErr> {
    let _ = tokio::fs::remove_file(icon_path()).await;
    db::set_config(&s.pool, "icon_updated_at", "0").await.map_err(|_| dberr())?;
    broadcast_server_updated(s, &["icon"]);
    Ok(())
}

/// GET /api/server/icon — public. 404 if there isn't one.
pub async fn serve_icon() -> axum::response::Response {
    use axum::response::IntoResponse;
    match tokio::fs::read(icon_path()).await {
        Ok(data) => (
            [(axum::http::header::CONTENT_TYPE, crate::pfp::image_mime(&data).unwrap_or("application/octet-stream"))],
            data,
        ).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ── Server theme ──────────────────────────────────────────────────────────────
//
// The same controls as the app's Settings → Appearance, set for the whole
// server: a theme color, an accent color, and an optional background image
// with blur and darken. Members see it while connected unless they've
// ticked "use my own theme" in their app. Colors live in config as JSON;
// the image is a file in server_assets like the banner and icon.

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ServerTheme {
    /// "#rrggbb", or None for the default gray.
    pub base:   Option<String>,
    pub accent: Option<String>,
    /// 0–100 (%)
    pub blur:   u8,
    /// 0–90 (%)
    pub dim:    u8,
    /// Changes whenever the background image does (0 = none).
    #[serde(default)]
    pub bg_updated_at: i64,
}

impl ServerTheme {
    pub fn is_default(&self) -> bool {
        self.base.is_none() && self.accent.is_none() && self.bg_updated_at == 0
    }
}

fn valid_hex(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit())
}

pub async fn server_theme(pool: &sqlx::SqlitePool) -> ServerTheme {
    db::get_config(pool, "theme").await.ok().flatten()
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or(ServerTheme { blur: 30, dim: 40, ..Default::default() })
}

async fn save_theme(pool: &sqlx::SqlitePool, t: &ServerTheme) -> Result<(), ApiErr> {
    let j = serde_json::to_string(t).map_err(|_| dberr())?;
    db::set_config(pool, "theme", &j).await.map_err(|_| dberr())
}

/// GET /api/admin/theme
pub async fn get_theme(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<ServerTheme>, ApiErr> {
    check_owner(&headers, &s)?;
    Ok(Json(server_theme(&s.pool).await))
}

#[derive(Deserialize)]
pub struct SetThemeReq {
    pub base:   Option<String>,
    pub accent: Option<String>,
    pub blur:   u8,
    pub dim:    u8,
}

/// POST /api/admin/theme {base, accent, blur, dim} — colors (null = default);
/// the background image is set separately (it's a file upload).
pub async fn set_theme(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(body): Json<SetThemeReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    change_theme(&s, body).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Shared with manage.rs.
pub(crate) async fn change_theme(s: &AppState, body: SetThemeReq) -> Result<(), ApiErr> {
    let norm = |c: Option<String>| -> Result<Option<String>, ApiErr> {
        match c.map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty()) {
            Some(c) if valid_hex(&c) => Ok(Some(c)),
            Some(_) => Err(bad("Colors must look like #1a2b3c")),
            None => Ok(None),
        }
    };
    let mut t = server_theme(&s.pool).await;
    t.base = norm(body.base)?;
    t.accent = norm(body.accent)?;
    t.blur = body.blur.min(100);
    t.dim = body.dim.min(90);
    save_theme(&s.pool, &t).await?;
    broadcast_server_updated(s, &["theme"]);
    Ok(())
}

const THEME_BG_MAX_BYTES: usize = 8 << 20;
fn theme_bg_path() -> std::path::PathBuf { server_assets_dir().join("theme_background") }

/// POST /api/admin/theme/background — raw PNG/JPEG bytes (the admin panel
/// scales it to at most 1920×1080 first).
pub async fn upload_theme_bg(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let at = save_theme_bg(&s, &body).await?;
    Ok(Json(serde_json::json!({ "ok": true, "bg_updated_at": at })))
}

/// Shared with manage.rs.
pub(crate) async fn save_theme_bg(s: &AppState, body: &[u8]) -> Result<i64, ApiErr> {
    if body.len() > THEME_BG_MAX_BYTES {
        return Err(bad("Background must be 8 MB or smaller"));
    }
    if !matches!(crate::pfp::image_mime(body), Some("image/png") | Some("image/jpeg")) {
        return Err(bad("Background must be a PNG or JPEG image"));
    }
    tokio::fs::write(theme_bg_path(), body).await.map_err(|_| bad("Could not save the background"))?;
    let mut t = server_theme(&s.pool).await;
    t.bg_updated_at = chrono::Utc::now().timestamp_millis();
    save_theme(&s.pool, &t).await?;
    broadcast_server_updated(s, &["theme"]);
    Ok(t.bg_updated_at)
}

/// DELETE /api/admin/theme/background
pub async fn delete_theme_bg(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    clear_theme_bg(&s).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Shared with manage.rs.
pub(crate) async fn clear_theme_bg(s: &AppState) -> Result<(), ApiErr> {
    let _ = tokio::fs::remove_file(theme_bg_path()).await;
    let mut t = server_theme(&s.pool).await;
    t.bg_updated_at = 0;
    save_theme(&s.pool, &t).await?;
    broadcast_server_updated(s, &["theme"]);
    Ok(())
}

/// GET /api/server/theme/background — members (session token) and the
/// admin panel (owner key). 404 if none.
pub async fn serve_theme_bg(headers: HeaderMap, State(s): State<Arc<AppState>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let is_admin = check_owner(&headers, &s).is_ok();
    let token = headers.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !is_admin && db::verify_token(&s.pool, token).await.ok().flatten().is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match tokio::fs::read(theme_bg_path()).await {
        Ok(data) => (
            [(axum::http::header::CONTENT_TYPE, crate::pfp::image_mime(&data).unwrap_or("application/octet-stream"))],
            data,
        ).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ── Members, owner crown, kicks and bans ─────────────────────────────────────

/// GET /api/admin/members — everyone registered on this server.
pub async fn list_members(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let rows = sqlx::query("SELECT u.public_key AS public_key, u.username AS username, u.created_at AS created_at,
                                   b.maker_key AS maker_key
                            FROM users u LEFT JOIN bots b ON b.public_key = u.public_key
                            ORDER BY u.username COLLATE NOCASE")
        .fetch_all(&s.pool).await.map_err(|_| dberr())?;
    let owner = owner_username(&s.pool).await;
    let (online, presence) = {
        let o = s.online.lock().unwrap();
        let p = s.presence.lock().unwrap();
        (o.keys().cloned().collect::<std::collections::HashSet<_>>(), p.clone())
    };
    let members: Vec<_> = rows.iter().map(|r| {
        let username: String = r.get("username");
        let pk: String = r.get("public_key");
        let status = if online.contains(&username) {
            presence.get(&username).cloned().unwrap_or_else(|| "online".into())
        } else { "offline".into() };
        serde_json::json!({
            "username": username,
            "fingerprint": pk.get(..32).unwrap_or(&pk),
            "joined_at": r.get::<String, _>("created_at"),
            "is_bot": r.try_get::<Option<String>, _>("maker_key").ok().flatten().is_some(),
            "status": status,
            "is_owner": owner.as_deref() == Some(username.as_str()),
        })
    }).collect();
    Ok(Json(serde_json::json!(members)))
}

#[derive(Deserialize)]
pub struct SetOwnerReq { pub username: Option<String> }

/// POST /api/admin/owner {username} — who gets the crown (null clears it).
pub async fn set_owner(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(body): Json<SetOwnerReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let name = body.username.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    if let Some(u) = &name {
        let exists = sqlx::query("SELECT 1 FROM users WHERE username = ?").bind(u)
            .fetch_optional(&s.pool).await.map_err(|_| dberr())?.is_some();
        if !exists { return Err(bad("No member with that username")); }
        if crate::bots::is_bot(&s.pool, u).await { return Err(bad("A bot can't own the server")); }
    }
    db::set_config(&s.pool, "owner_username", name.as_deref().unwrap_or("")).await.map_err(|_| dberr())?;
    crate::ws::broadcast_users(&s);
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct KickReq {
    #[serde(default)]
    pub ban:    bool,
    #[serde(default)]
    pub reason: String,
}

/// POST /api/admin/members/:username/kick {ban, reason}
///
/// Kick: signs them out everywhere (sessions deleted, open connections
/// closed with a "kicked" notice) and removes their membership, so they
/// drop off the member list. Like a Discord kick, they can come back by
/// joining again (with the join key, if one is set).
/// Ban: the same, plus their account key is refused on every future join.
pub async fn kick_member(
    headers: HeaderMap,
    Path(username): Path<String>,
    State(s): State<Arc<AppState>>,
    Json(body): Json<KickReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    if crate::plugins::is_plugin_user(&s.pool, &username).await {
        return Err(bad("This is one of the server's plugins — remove it in Plugins instead"));
    }
    kick_user(&s, &username, body.ban, &body.reason).await?;
    tracing::info!("admin: {} {username}", if body.ban { "banned" } else { "kicked" });
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Kicks (or bans) a member — shared by the admin panel and members whose
/// roles allow kicking/banning (see roles::kick_member).
pub(crate) async fn kick_user(s: &Arc<AppState>, username: &str, ban: bool, reason: &str) -> Result<(), ApiErr> {
    remove_member(s, username, if ban { Removal::Banned } else { Removal::Kicked }, reason).await
}

/// How a member went: kicked, banned, or left by themselves (departures.rs).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Removal { Kicked, Banned, Left }

/// Takes a member off the server: their sessions, membership, roles and
/// call. Noted in departures.rs (bots and plugins aren't — they come and go
/// with whoever added them).
pub(crate) async fn remove_member(s: &Arc<AppState>, username: &str, how: Removal, reason: &str) -> Result<(), ApiErr> {
    let row = sqlx::query("SELECT public_key FROM users WHERE username = ?").bind(username)
        .fetch_optional(&s.pool).await.map_err(|_| dberr())?
        .ok_or_else(|| bad("No member with that username"))?;
    let public_key: String = row.get("public_key");
    let reason: String = reason.trim().chars().take(200).collect();
    let body = KickReq { ban: how == Removal::Banned, reason: reason.clone() };
    let username = username.to_string();
    if !crate::bots::is_bot(&s.pool, &username).await && !crate::plugins::is_plugin_user(&s.pool, &username).await {
        let kind = match how { Removal::Left => "left", Removal::Kicked => "kicked", Removal::Banned => "banned" };
        crate::departures::record(&s.pool, &public_key, &username, kind).await;
    }

    if body.ban {
        sqlx::query("INSERT OR REPLACE INTO bans (public_key, username, reason, banned_at) VALUES (?, ?, ?, ?)")
            .bind(&public_key).bind(&username).bind(&reason).bind(chrono::Utc::now().to_rfc3339())
            .execute(&s.pool).await.map_err(|_| dberr())?;
    }
    sqlx::query("DELETE FROM sessions WHERE username = ?").bind(&username).execute(&s.pool).await.map_err(|_| dberr())?;
    sqlx::query("DELETE FROM users WHERE username = ?").bind(&username).execute(&s.pool).await.map_err(|_| dberr())?;
    if owner_username(&s.pool).await.as_deref() == Some(username.as_str()) {
        let _ = db::set_config(&s.pool, "owner_username", "").await;
    }
    // Their open connections see this, pass it to the client, and close.
    // A kick takes their roles too (as on Discord); they rejoin with none.
    let _ = sqlx::query("DELETE FROM member_roles WHERE public_key = ?").bind(&public_key).execute(&s.pool).await;
    // A bot that's kicked or banned is no longer added here: it needs adding
    // again (bots.rs).
    crate::bots::forget(&s.pool, &public_key).await;
    // Out of any call now — not left "reconnecting" there for a minute.
    crate::ws::drop_from_voice(s, &username).await;
    // (Leaving yourself ends your connections the same way, marked as
    // left so the app doesn't call it a kick.)
    crate::ws::send_to_user(s, &username, serde_json::json!({
        "type": "kicked", "banned": body.ban, "reason": reason, "left": how == Removal::Left,
    }));
    crate::ws::broadcast_users(s);
    let _ = s.tx.send(serde_json::json!({ "type": "roles_updated" }).to_string());
    Ok(())
}

/// GET /api/admin/bans
pub async fn list_bans(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    let rows = sqlx::query("SELECT public_key, username, reason, banned_at FROM bans ORDER BY banned_at DESC")
        .fetch_all(&s.pool).await.map_err(|_| dberr())?;
    Ok(Json(serde_json::json!(rows.iter().map(|r| {
        let pk: String = r.get("public_key");
        serde_json::json!({
            "public_key": pk, "fingerprint": pk.get(..32).unwrap_or(&pk),
            "username": r.get::<String, _>("username"), "reason": r.get::<String, _>("reason"),
            "banned_at": r.get::<String, _>("banned_at"),
        })
    }).collect::<Vec<_>>())))
}

/// DELETE /api/admin/bans/:public_key — lift a ban (they can join again).
pub async fn unban(
    headers: HeaderMap,
    Path(public_key): Path<String>,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    check_owner(&headers, &s)?;
    sqlx::query("DELETE FROM bans WHERE public_key = ?").bind(&public_key).execute(&s.pool).await.map_err(|_| dberr())?;
    Ok(Json(serde_json::json!({ "ok": true })))
}
