use axum::{extract::State, http::StatusCode, Extension, Json};
use ed25519_dalek::{Signature, VerifyingKey, Verifier};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{db, state::AppState, utils};

const CHALLENGE_TTL: Duration = Duration::from_secs(60);

// ── Types ─────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct ServerInfoResp {
    pub name:              String,
    pub requires_key:      bool,
    pub description:       String,
    /// Changes whenever the banner does (0 = no banner), so clients know
    /// when to refetch /api/server/banner.
    pub banner_updated_at: i64,
    /// Same idea for the server icon at /api/server/icon.
    pub icon_updated_at:   i64,
    pub owner:             Option<String>,
    /// The server's own theme, or None if it's using the default look.
    pub theme:             Option<crate::admin::ServerTheme>,
    /// The largest file it takes, in MB (0 = no limit) — so the app can say
    /// a file's too big before uploading any of it.
    pub max_upload_mb:     u64,
    /// The TLS certificate's fingerprint (tls.rs). Only for showing: an app
    /// checks the certificate it actually got, never this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint:   Option<String>,    /// Stores and relays ML-DSA signatures (keys, boxes, call hellos,
    /// member-list entries): apps require them only where this is true.
    pub pq_sigs:           bool,
    /// It refuses the old sign-in (CHRISCORD_REQUIRE_JOIN_V2): every app
    /// here is current, so the owner's app makes its member list
    /// quantum-safe only (the apps' roster.go: opPQOnly).
    pub require_join_v2:   bool,
    /// Which program and commit this is (build_info.rs), for the server
    /// info card's version check.
    pub build:             crate::build_info::BuildInfo,
}

#[derive(Deserialize)]
pub struct ChallengeReq {
    pub public_key: String, // hex-encoded Ed25519 public key
}

#[derive(Serialize)]
pub struct ChallengeResp {
    pub nonce: String, // hex-encoded 32-byte random nonce
}

#[derive(Deserialize)]
pub struct JoinReq {
    pub username:   String,
    pub server_key: Option<String>,
    /// An invite code (from an invite link) — lets someone join without the key.
    #[serde(default)]
    pub invite:     Option<String>,
    pub public_key: String,  // hex-encoded Ed25519 public key
    pub nonce:      String,  // the nonce we issued
    pub signature:  String,  // hex-encoded Ed25519 signature (see sig_v)
    /// 2: the signature is over tls::join_message(binding, nonce, public
    /// key). Missing or 1: over the bare nonce bytes (older apps, bots).
    #[serde(default)]
    pub sig_v:      Option<u32>,
    /// Which server the app thinks it's signing in to (tls.rs).
    #[serde(default)]
    pub binding:    Option<String>,
    /// Bots only: the certificate from the bot's maker (bots.rs). A bot
    /// always joins with it, and never with the join key or an invite.
    #[serde(default)]
    pub bot:        Option<crate::bots::BotCert>,
    /// Bots only: what it is, e.g. "chriscord-musicbot/0.5.0".
    #[serde(default)]
    pub client:     Option<String>,
}

#[derive(Serialize)]
pub struct JoinResp {
    pub token:       String,
    pub username:    String,
    pub fingerprint: String, // first 32 hex chars of public key — display identity
    /// Statuses travel as encrypted blobs ("presence" in ws.rs): the app
    /// sends no readable status here.
    pub encrypted_presence: bool,
    /// Signed in as a bot (bots.rs).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub bot: bool,
}

type ApiErr = (StatusCode, Json<serde_json::Value>);

fn err(code: StatusCode, msg: &str) -> ApiErr {
    (code, Json(serde_json::json!({ "error": msg })))
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// GET /api/info — public.
pub async fn server_info(State(s): State<Arc<AppState>>) -> Json<ServerInfoResp> {
    let name = db::get_config(&s.pool, "server_name").await
        .unwrap_or(None).unwrap_or_else(|| "Chriscord Server".to_string());
    let sk = db::get_config(&s.pool, "server_key").await.unwrap_or(None);
    Json(ServerInfoResp {
        name,
        requires_key: sk.map(|k| !k.is_empty()).unwrap_or(false),
        description: db::get_config(&s.pool, "server_description").await.unwrap_or(None).unwrap_or_default(),
        banner_updated_at: crate::admin::banner_updated_at(&s.pool).await,
        icon_updated_at: crate::admin::icon_updated_at(&s.pool).await,
        theme: Some(crate::admin::server_theme(&s.pool).await).filter(|t| !t.is_default()),
        owner: crate::admin::owner_username(&s.pool).await,
        max_upload_mb: crate::admin::upload_limit_mb(&s.pool).await,
        tls_fingerprint: Some(crate::tls::get().fingerprint.clone()).filter(|f| !f.is_empty()),
        pq_sigs: true,
        require_join_v2: crate::tls::get().require_v2,
        build: crate::build_info::get(),
    })
}

/// POST /api/challenge — client sends their public key, gets back a nonce to sign.
/// The nonce is stored server-side and expires after 60 seconds.
pub async fn challenge(
    State(s):   State<Arc<AppState>>,
    Json(body): Json<ChallengeReq>,
) -> Result<Json<ChallengeResp>, ApiErr> {
    // Basic public key validation: Ed25519 pubkey = 32 bytes = 64 hex chars
    if body.public_key.len() != 64 {
        return Err(err(StatusCode::BAD_REQUEST, "Invalid public key format (expected 64 hex chars)"));
    }
    hex::decode(&body.public_key)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "Public key must be hex-encoded"))?;

    // Generate a 32-byte random nonce
    let nonce = utils::generate_hex(64); // 32 bytes = 64 hex chars

    // Store nonce → (issued_at, public_key), clean up expired ones
    {
        let mut challenges = s.challenges.lock().unwrap();
        let now = Instant::now();
        challenges.retain(|_, (issued_at, _)| now.duration_since(*issued_at) < CHALLENGE_TTL);
        challenges.insert(nonce.clone(), (now, body.public_key));
    }

    Ok(Json(ChallengeResp { nonce }))
}

/// POST /api/join — verify the signed nonce and issue a session token.
pub async fn join(
    State(s):   State<Arc<AppState>>,
    conn:       Option<Extension<crate::tls::Conn>>,
    Json(body): Json<JoinReq>,
) -> Result<Json<JoinResp>, ApiErr> {
    // ── 1. Validate inputs ────────────────────────────────────────────────────
    let username = body.username.trim().to_string();
    if username.is_empty() || username.len() > 32 {
        return Err(err(StatusCode::BAD_REQUEST, "Username must be 1–32 characters"));
    }

    // ── 3. Retrieve and consume the challenge nonce ───────────────────────────
    let stored_pubkey = {
        let mut challenges = s.challenges.lock().unwrap();
        let now = Instant::now();
        // Remove and return the stored entry for this nonce
        match challenges.remove(&body.nonce) {
            Some((issued_at, pk)) if now.duration_since(issued_at) < CHALLENGE_TTL => pk,
            Some(_) => return Err(err(StatusCode::UNAUTHORIZED, "Challenge expired")),
            None    => return Err(err(StatusCode::UNAUTHORIZED, "Unknown or already-used challenge")),
        }
    };

    // The public key in the join request must match the one we issued the challenge to
    if stored_pubkey != body.public_key {
        return Err(err(StatusCode::UNAUTHORIZED, "Public key mismatch"));
    }

    // ── 4. Verify Ed25519 signature ───────────────────────────────────────────
    let pubkey_bytes = hex::decode(&body.public_key)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid public key encoding"))?;
    let sig_bytes = hex::decode(&body.signature)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid signature encoding"))?;
    let nonce_bytes = hex::decode(&body.nonce)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid nonce encoding"))?;

    let vk = VerifyingKey::from_bytes(
        pubkey_bytes.as_slice().try_into()
            .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid public key length"))?,
    ).map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid public key"))?;

    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "Invalid signature length"))?;

    // v2 signs a message that says it's a sign-in, to which server (tls.rs);
    // v1 signed the bare nonce, which let a server get anything signed.
    let conn = conn.map(|Extension(c)| c).unwrap_or_default();
    let signed: Vec<u8> = match body.sig_v.unwrap_or(1) {
        2 => {
            let binding = body.binding.as_deref().unwrap_or("");
            if !crate::tls::binding_ok(binding, conn) {
                return Err(err(StatusCode::UNAUTHORIZED,
                    "This sign-in was made for a different server (or a different certificate) — reconnect"));
            }
            crate::tls::join_message(binding, &body.nonce, &body.public_key)
        }
        1 => {
            if !crate::tls::note_v1_join(&body.public_key) {
                return Err(err(StatusCode::UPGRADE_REQUIRED, "This server needs an updated app to sign in"));
            }
            nonce_bytes
        }
        _ => return Err(err(StatusCode::BAD_REQUEST, "Unknown sign-in version")),
    };
    vk.verify(&signed, &sig)
        .map_err(|_| err(StatusCode::UNAUTHORIZED, "Signature verification failed"))?;

    // ── 4b. Banned keys can't join ───────────────────────────────────────────
    let banned = sqlx::query("SELECT 1 FROM bans WHERE public_key = ?")
        .bind(&body.public_key).fetch_optional(&s.pool).await
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?.is_some();
    if banned {
        return Err(err(StatusCode::FORBIDDEN, "You are banned from this server"));
    }

    // ── 4c. Bots ──────────────────────────────────────────────────────────────
    // A bot comes in only with its certificate, and only once someone has
    // added it here; a key that was added as a bot can't join without one.
    let public_key = body.public_key.to_lowercase();
    if let Some(cert) = &body.bot {
        let name = crate::bots::join(&s, cert, &public_key, body.client.as_deref()).await?;
        let token = utils::generate_hex(64);
        sqlx::query("INSERT INTO sessions (token, username, public_key, created_at) VALUES (?, ?, ?, ?)")
            .bind(&token).bind(&name).bind(&public_key).bind(chrono::Utc::now().to_rfc3339())
            .execute(&s.pool).await
            .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?;
        crate::bots::session_started(&token, &public_key);
        return Ok(Json(JoinResp { token, username: name, fingerprint: public_key[..32].to_string(), encrypted_presence: true, bot: true }));
    }
    let is_bot_key = sqlx::query("SELECT 1 FROM bots WHERE public_key = ?").bind(&public_key)
        .fetch_optional(&s.pool).await
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?.is_some();
    if is_bot_key {
        return Err(err(StatusCode::FORBIDDEN, "This key belongs to a bot here, so it has to join with its bot certificate"));
    }

    // ── 5. Register or verify the user record (TOFU) ──────────────────────────
    // TOFU: first time this public key is seen, register it with the claimed username.
    // If the key is already known, verify the username matches.
    // If the username is taken by a different key, reject.
    let existing_user = sqlx::query(
        "SELECT public_key, username FROM users WHERE public_key = ? OR username = ?",
    )
    .bind(&body.public_key)
    .bind(&username)
    .fetch_all(&s.pool)
    .await
    .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?;

    for row in &existing_user {
        let row_pk:   String = sqlx::Row::get(row, "public_key");
        let row_name: String = sqlx::Row::get(row, "username");

        if row_pk == body.public_key {
            // This key is registered — enforce the stored username
            if row_name != username {
                return Err(err(
                    StatusCode::CONFLICT,
                    &format!("This key is registered as '{}'. Use that username.", row_name),
                ));
            }
        } else {
            // Different key, same username — username is taken
            return Err(err(
                StatusCode::CONFLICT,
                "Username already registered to a different key",
            ));
        }
    }

    // ── 5b. Who may join ──────────────────────────────────────────────────────
    // Someone who's already a member (this key is registered here) just
    // signs in. A newcomer needs the join key, if one is set — or a valid
    // invite code, which is the point of invite links: they never contain
    // the key. (This runs after the signature check, so "already a member"
    // is proven, not claimed.)
    let is_member = existing_user.iter().any(|r| sqlx::Row::get::<String, _>(r, "public_key") == body.public_key);
    let invite = body.invite.as_deref().map(str::trim).filter(|c| !c.is_empty());
    let mut used_invite = None;
    if !is_member {
        let key = db::get_config(&s.pool, "server_key").await
            .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?
            .filter(|k| !k.is_empty());
        let key_ok = key.as_deref().map_or(true, |k| body.server_key.as_deref() == Some(k));
        if let Some(code) = invite {
            if crate::invites::is_valid(&s.pool, code).await {
                used_invite = Some(code.to_string());
            } else if !key_ok {
                return Err(err(StatusCode::UNAUTHORIZED, "This invite link has expired — ask for a new one"));
            }
        } else if !key_ok {
            return Err(err(StatusCode::UNAUTHORIZED, "Invalid server key"));
        }
    }

    // Register on first use
    if existing_user.is_empty() {
        // An imported (Discord) member going by this name gets another one,
        // so nobody takes the newcomer for them (imports.rs).
        crate::imports::make_way_for(&s, &username).await;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO users (public_key, username, created_at) VALUES (?, ?, ?)",
        )
        .bind(&body.public_key)
        .bind(&username)
        .bind(&now)
        .execute(&s.pool)
        .await
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?;
        if let Some(code) = &used_invite { crate::invites::record_use(&s.pool, code).await; }
        crate::departures::forget(&s.pool, &body.public_key).await; // back again: off the "left" list
        // "<name> joined the server." in the welcome channel.
        crate::messages::post_join_message(&s, &username).await;
    }

    // ── 6. Issue session token ────────────────────────────────────────────────
    let token = utils::generate_hex(64);
    let now   = chrono::Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO sessions (token, username, public_key, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&token)
    .bind(&username)
    .bind(&body.public_key)
    .bind(&now)
    .execute(&s.pool)
    .await
    .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "DB error"))?;

    let fingerprint = body.public_key[..32].to_string();

    Ok(Json(JoinResp { token, username, fingerprint, encrypted_presence: true, bot: false }))
}
