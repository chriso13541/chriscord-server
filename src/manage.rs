// manage.rs — managing the server from the app, for members whose roles
// allow it, so the owner doesn't have to hand out the owner key.
//
//   Manage Server   (roles::MANAGE_SERVER): name, description, icon,
//                   banner, theme, and which channel join messages go to;
//                   and seeing what the server's files take up.
//   Manage Channels (roles::MANAGE_CHANNELS): create, rename and delete
//                   categories and channels, and choose which roles see
//                   the private ones (rearranging is layout.rs).
//
//   The owner's own account (the member with the crown, nobody else):
//                   the upload limit, and whose the imported messages are
//                   (imports.rs).
//
// Everything else — the join key, roles, members' roles, the crown, bans,
// plugins, hosting, importing — stays in the owner's admin panel
// (admin.rs), which these endpoints share their code with.
//
// Channels go by what the member can see: one they can't see answers 404
// like it doesn't exist (access.rs), a category holding channels hidden
// from them can't be deleted by them, and someone who isn't an
// Administrator can't make something private without including one of
// their own roles (they'd lock themselves out of what they just made).
// The owner and Administrators see everything, so none of that limits them.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use sqlx::Row;
use std::collections::HashSet;
use std::sync::Arc;

use crate::admin::{self, ApiErr};
use crate::{access, db, imports, roles, state::AppState};

fn err(code: StatusCode, msg: &str) -> ApiErr { (code, Json(serde_json::json!({ "error": msg }))) }
fn dberr() -> ApiErr { err(StatusCode::INTERNAL_SERVER_ERROR, "DB error") }
fn bad(msg: &str) -> ApiErr { err(StatusCode::BAD_REQUEST, msg) }
fn not_found(what: &str) -> ApiErr { err(StatusCode::NOT_FOUND, &format!("{what} not found")) }
fn ok() -> Json<serde_json::Value> { Json(serde_json::json!({ "ok": true })) }

/// The signed-in member, if they have `perm`.
async fn member_with(h: &HeaderMap, s: &AppState, perm: u64, what: &str) -> Result<String, ApiErr> {
    let token = h.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("");
    let user = db::verify_token(&s.pool, token).await.map_err(|_| dberr())?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    roles::require(&s.pool, &user, perm, what).await?;
    Ok(user)
}

/// The signed-in member, if they're the one with the crown.
async fn owner(h: &HeaderMap, s: &AppState, what: &str) -> Result<String, ApiErr> {
    let token = h.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("");
    let user = db::verify_token(&s.pool, token).await.map_err(|_| dberr())?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    if admin::owner_username(&s.pool).await.as_deref() != Some(user.as_str()) {
        return Err(err(StatusCode::FORBIDDEN, &format!("Only the server's owner can {what}")));
    }
    Ok(user)
}

// ── Server settings (Manage Server) ──────────────────────────────────────────

/// GET /api/manage/server — the settings a Manage Server member can change.
pub async fn get_server(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    let cfg = |k: &'static str| { let pool = s.pool.clone(); async move { db::get_config(&pool, k).await.ok().flatten().unwrap_or_default() } };
    let name = Some(cfg("server_name").await).filter(|n| !n.is_empty()).unwrap_or_else(|| "Chriscord Server".into());
    Ok(Json(serde_json::json!({
        "name": name,
        "description": cfg("server_description").await,
        // A board id, "" = the first text channel, or "off".
        "join_channel": cfg("join_channel").await,
        "icon_updated_at": admin::icon_updated_at(&s.pool).await,
        "banner_updated_at": admin::banner_updated_at(&s.pool).await,
        "max_name_chars": admin::MAX_SERVER_NAME_CHARS,
        "max_description_chars": admin::MAX_DESCRIPTION_CHARS,
    })))
}

#[derive(Deserialize)]
pub struct ServerReq {
    pub name: Option<String>,
    pub description: Option<String>,
    pub join_channel: Option<String>,
}

/// PUT /api/manage/server {name?, description?, join_channel?}
pub async fn put_server(headers: HeaderMap, State(s): State<Arc<AppState>>, Json(b): Json<ServerReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    // Join messages can only be pointed at a channel this member can see.
    if let Some(ch) = b.join_channel.as_deref().map(str::trim).filter(|c| !c.is_empty() && *c != "off") {
        if !access::can_view_board(&s.pool, &user, ch).await { return Err(not_found("Channel")); }
    }
    admin::apply_public_settings(&s, b.name.as_deref(), b.description.as_deref(), b.join_channel.as_deref()).await?;
    admin::broadcast_server_updated(&s, &["settings"]);
    tracing::info!("{user} changed the server settings in the app");
    Ok(ok())
}

/// POST /api/manage/server/icon — the image's bytes as the body.
pub async fn put_icon(headers: HeaderMap, State(s): State<Arc<AppState>>, body: axum::body::Bytes) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    let at = admin::save_icon(&s, &body).await?;
    tracing::info!("{user} changed the server icon");
    Ok(Json(serde_json::json!({ "ok": true, "icon_updated_at": at })))
}

/// DELETE /api/manage/server/icon
pub async fn delete_icon(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    admin::clear_icon(&s).await?;
    tracing::info!("{user} removed the server icon");
    Ok(ok())
}

/// POST /api/manage/server/banner — the image's bytes as the body.
pub async fn put_banner(headers: HeaderMap, State(s): State<Arc<AppState>>, body: axum::body::Bytes) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    let at = admin::save_banner(&s, &body).await?;
    tracing::info!("{user} changed the server banner");
    Ok(Json(serde_json::json!({ "ok": true, "banner_updated_at": at })))
}

/// DELETE /api/manage/server/banner
pub async fn delete_banner(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    admin::clear_banner(&s).await?;
    tracing::info!("{user} removed the server banner");
    Ok(ok())
}

/// GET /api/manage/theme — the server's own look.
pub async fn get_theme(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<admin::ServerTheme>, ApiErr> {
    member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    Ok(Json(admin::server_theme(&s.pool).await))
}

/// PUT /api/manage/theme {base, accent, blur, dim}
pub async fn put_theme(headers: HeaderMap, State(s): State<Arc<AppState>>, Json(b): Json<admin::SetThemeReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    admin::change_theme(&s, b).await?;
    tracing::info!("{user} changed the server's theme");
    Ok(ok())
}

/// POST /api/manage/theme/background — a PNG's or JPEG's bytes as the body.
pub async fn put_theme_bg(headers: HeaderMap, State(s): State<Arc<AppState>>, body: axum::body::Bytes) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    let at = admin::save_theme_bg(&s, &body).await?;
    tracing::info!("{user} changed the server's background");
    Ok(Json(serde_json::json!({ "ok": true, "bg_updated_at": at })))
}

/// DELETE /api/manage/theme/background
pub async fn delete_theme_bg(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    admin::clear_theme_bg(&s).await?;
    tracing::info!("{user} removed the server's background");
    Ok(ok())
}

/// GET /api/manage/storage — what the server's files take up, how full its
/// disk is, and the upload limit.
pub async fn storage(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    member_with(&headers, &s, roles::MANAGE_SERVER, "manage the server").await?;
    let mut j = admin::storage_used().await?;
    j["max_upload_mb"] = admin::upload_limit_mb(&s.pool).await.into();
    j["most_upload_mb"] = admin::MAX_UPLOAD_MB.into();
    Ok(Json(j))
}

// ── The owner's own account ──────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct UploadsReq { pub max_upload_mb: u64 }

/// PUT /api/manage/uploads {max_upload_mb} — 0: no limit.
pub async fn put_uploads(headers: HeaderMap, State(s): State<Arc<AppState>>, Json(b): Json<UploadsReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = owner(&headers, &s, "change the upload limit").await?;
    admin::set_upload_limit(&s, b.max_upload_mb).await?;
    admin::broadcast_server_updated(&s, &["settings"]);
    tracing::info!("{user} set the upload limit to {} MB in the app", b.max_upload_mb);
    Ok(ok())
}

const LINKING: &str = "link imported members";

/// GET /api/manage/imported
pub async fn imported(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    owner(&headers, &s, LINKING).await?;
    imports::imported_people(&s).await
}

/// POST /api/manage/imported/:source/:id/link {username}
pub async fn link(headers: HeaderMap, Path((source, id)): Path<(String, String)>, State(s): State<Arc<AppState>>, Json(b): Json<imports::LinkReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    owner(&headers, &s, LINKING).await?;
    imports::link(&s, source, id, b).await
}

/// POST /api/manage/imported/:source/:id/unlink
pub async fn unlink(headers: HeaderMap, Path((source, id)): Path<(String, String)>, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    owner(&headers, &s, LINKING).await?;
    imports::unlink(&s, source, id).await
}

/// DELETE /api/manage/imported/:source/:id/requests/:public_key
pub async fn deny(headers: HeaderMap, Path((source, id, key)): Path<(String, String, String)>, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    owner(&headers, &s, LINKING).await?;
    imports::deny(&s, source, id, key).await
}

// ── Channels (Manage Channels) ───────────────────────────────────────────────

/// What the member can see (None: everything), and their own roles.
async fn scope(s: &AppState, user: &str) -> (Option<access::Visible>, HashSet<String>) {
    let visible = access::visible_for(&s.pool, user).await;
    let mine = sqlx::query("SELECT m.role_id FROM member_roles m JOIN users u ON u.public_key = m.public_key WHERE u.username = ?")
        .bind(user).fetch_all(&s.pool).await.unwrap_or_default()
        .iter().map(|r| r.get::<String, _>("role_id")).collect();
    (visible, mine)
}

/// The roles a private category or channel is limited to: real roles only
/// (@everyone and unknown ids are dropped), and — for someone who doesn't
/// see everything — at least one of their own.
async fn clean_roles(s: &AppState, private: bool, ids: &[String], sees_all: bool, mine: &HashSet<String>) -> Result<Vec<String>, ApiErr> {
    if !private { return Ok(Vec::new()); }
    let known: HashSet<String> = sqlx::query("SELECT id FROM roles WHERE is_default = 0").fetch_all(&s.pool).await
        .map_err(|_| dberr())?.iter().map(|r| r.get("id")).collect();
    let mut out: Vec<String> = Vec::new();
    for id in ids { if known.contains(id) && !out.contains(id) { out.push(id.clone()); } }
    if !sees_all && !out.iter().any(|id| mine.contains(id)) {
        return Err(bad("Include one of your own roles — otherwise you couldn't see it yourself"));
    }
    Ok(out)
}

/// GET /api/manage/channels — the categories and channels this member can
/// see, with who can see each, and the server's roles to choose from.
pub async fn list(headers: HeaderMap, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    let (visible, mine) = scope(&s, &user).await;
    let mut role_lists: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for r in sqlx::query("SELECT target_id, role_id FROM channel_roles").fetch_all(&s.pool).await.map_err(|_| dberr())? {
        role_lists.entry(r.get("target_id")).or_default().push(r.get("role_id"));
    }
    let sees_room = |id: &str| visible.as_ref().map_or(true, |v| v.rooms.contains(id));
    let sees_board = |id: &str| visible.as_ref().map_or(true, |v| v.boards.contains(id));

    let boards = sqlx::query("SELECT id, room_id, name, is_private FROM boards ORDER BY position, created_at")
        .fetch_all(&s.pool).await.map_err(|_| dberr())?;
    let mut categories = Vec::new();
    for r in sqlx::query("SELECT id, name, is_private, room_type FROM rooms ORDER BY position, created_at")
        .fetch_all(&s.pool).await.map_err(|_| dberr())? {
        let id: String = r.get("id");
        if !sees_room(&id) { continue; }
        let in_room: Vec<_> = boards.iter().filter(|b| b.get::<String, _>("room_id") == id).collect();
        let channels: Vec<_> = in_room.iter().filter(|b| sees_board(&b.get::<String, _>("id"))).map(|b| {
            let bid: String = b.get("id");
            serde_json::json!({
                "id": bid, "name": b.get::<String, _>("name"),
                "private": b.get::<i64, _>("is_private") != 0,
                "role_ids": role_lists.get(&bid).cloned().unwrap_or_default(),
            })
        }).collect();
        categories.push(serde_json::json!({
            "id": id, "name": r.get::<String, _>("name"), "room_type": r.get::<String, _>("room_type"),
            "private": r.get::<i64, _>("is_private") != 0,
            "role_ids": role_lists.get(&id).cloned().unwrap_or_default(),
            // Channels in it this member can't see: they can't delete it.
            "hidden_channels": in_room.len() - channels.len(),
            "channels": channels,
        }));
    }
    let roles: Vec<_> = sqlx::query("SELECT id, name, color, position FROM roles WHERE is_default = 0 ORDER BY position DESC, created_at")
        .fetch_all(&s.pool).await.map_err(|_| dberr())?.iter().map(|r| serde_json::json!({
            "id": r.get::<String, _>("id"), "name": r.get::<String, _>("name"),
            "color": r.get::<String, _>("color"), "position": r.get::<i64, _>("position"),
        })).collect();
    Ok(Json(serde_json::json!({
        "categories": categories, "roles": roles,
        // Whether privacy settings need one of your own roles.
        "sees_all": visible.is_none(), "my_role_ids": mine,
        "max_name_chars": admin::MAX_CHANNEL_NAME_CHARS,
    })))
}

#[derive(Deserialize)]
pub struct NewRoomReq {
    pub name: String,
    #[serde(default)] pub room_type: Option<String>,
    #[serde(default)] pub private: bool,
    #[serde(default)] pub role_ids: Vec<String>,
}

/// POST /api/manage/rooms {name, room_type, private, role_ids}
pub async fn create_room(headers: HeaderMap, State(s): State<Arc<AppState>>, Json(b): Json<NewRoomReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    let (visible, mine) = scope(&s, &user).await;
    let role_ids = clean_roles(&s, b.private, &b.role_ids, visible.is_none(), &mine).await?;
    let (id, name, room_type) = admin::new_room(&s, &b.name, b.room_type.as_deref(), b.private, &role_ids).await?;
    tracing::info!("{user} created the category {name:?}");
    Ok(Json(serde_json::json!({ "id": id, "name": name, "room_type": room_type })))
}

#[derive(Deserialize)]
pub struct NewBoardReq {
    pub room_id: String,
    pub name: String,
    #[serde(default)] pub private: bool,
    #[serde(default)] pub role_ids: Vec<String>,
}

/// POST /api/manage/boards {room_id, name, private, role_ids}
pub async fn create_board(headers: HeaderMap, State(s): State<Arc<AppState>>, Json(b): Json<NewBoardReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    let (visible, mine) = scope(&s, &user).await;
    if visible.as_ref().is_some_and(|v| !v.rooms.contains(&b.room_id)) { return Err(not_found("Category")); }
    let role_ids = clean_roles(&s, b.private, &b.role_ids, visible.is_none(), &mine).await?;
    let (id, name) = admin::new_board(&s, &b.room_id, &b.name, b.private, &role_ids).await?;
    tracing::info!("{user} created the channel {name:?}");
    Ok(Json(serde_json::json!({ "id": id, "name": name })))
}

#[derive(Deserialize)]
pub struct EditReq {
    pub name: Option<String>,
    /// With role_ids: who can see it. Left out: unchanged.
    pub private: Option<bool>,
    #[serde(default)] pub role_ids: Vec<String>,
}

async fn edit(s: &Arc<AppState>, user: &str, table: &str, id: &str, b: &EditReq) -> Result<(), ApiErr> {
    let (visible, mine) = scope(s, user).await;
    let seen = visible.as_ref().map_or(true, |v| if table == "rooms" { v.rooms.contains(id) } else { v.boards.contains(id) });
    let what = if table == "rooms" { "Category" } else { "Channel" };
    if !seen { return Err(not_found(what)); }
    // Check everything before changing anything.
    let name = b.name.as_deref().map(|n| admin::clean_channel_name(n, what)).transpose()?;
    let access = match b.private {
        Some(p) => Some(access::AccessReq { private: p, role_ids: clean_roles(s, p, &b.role_ids, visible.is_none(), &mine).await? }),
        None => None,
    };
    if let Some(n) = name { admin::set_name(s, table, id, &n).await?; }
    if let Some(a) = access { access::set_access(s, table, id, &a).await?; }
    tracing::info!("{user} edited the {} {id}", what.to_lowercase());
    Ok(())
}

/// PATCH /api/manage/rooms/:id {name?, private?, role_ids?}
pub async fn edit_room(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>, Json(b): Json<EditReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    edit(&s, &user, "rooms", &id, &b).await?;
    Ok(ok())
}

/// PATCH /api/manage/boards/:id {name?, private?, role_ids?}
pub async fn edit_board(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>, Json(b): Json<EditReq>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    edit(&s, &user, "boards", &id, &b).await?;
    Ok(ok())
}

/// DELETE /api/manage/rooms/:id — the category, its channels and their
/// messages. Not while it holds channels this member can't see.
pub async fn delete_room(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    let (visible, _) = scope(&s, &user).await;
    if let Some(v) = &visible {
        if !v.rooms.contains(&id) { return Err(not_found("Category")); }
        let hidden = sqlx::query("SELECT id FROM boards WHERE room_id = ?").bind(&id).fetch_all(&s.pool).await.map_err(|_| dberr())?
            .iter().any(|r| !v.boards.contains(&r.get::<String, _>("id")));
        if hidden {
            return Err(err(StatusCode::FORBIDDEN, "This category has channels you can't see, so you can't delete it"));
        }
    } else if sqlx::query("SELECT 1 FROM rooms WHERE id = ?").bind(&id).fetch_optional(&s.pool).await.map_err(|_| dberr())?.is_none() {
        return Err(not_found("Category"));
    }
    admin::remove_room(&s, &id).await?;
    tracing::info!("{user} deleted the category {id}");
    Ok(ok())
}

/// DELETE /api/manage/boards/:id — the channel and its messages.
pub async fn delete_board(headers: HeaderMap, Path(id): Path<String>, State(s): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiErr> {
    let user = member_with(&headers, &s, roles::MANAGE_CHANNELS, "manage channels").await?;
    access::require_board(&s.pool, &user, &id).await?;
    if sqlx::query("SELECT 1 FROM boards WHERE id = ?").bind(&id).fetch_optional(&s.pool).await.map_err(|_| dberr())?.is_none() {
        return Err(not_found("Channel"));
    }
    admin::remove_board(&s, &id).await;
    tracing::info!("{user} deleted the channel {id}");
    Ok(ok())
}
