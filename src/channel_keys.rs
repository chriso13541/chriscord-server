// channel_keys.rs — keys for end-to-end encrypted messages (the app's
// textcrypt.go). The server only stores and hands out sealed copies: it
// can't open any of them, and messages reach it already encrypted.
//
// Each channel's key comes in numbered generations. For each generation the
// server keeps one sealed copy ("box") per member, made by a member who had
// the key, for the recipient's published encryption key. People are
// identified by their identity key (users.public_key), not their name.
//
//   PUT  /api/e2ee/enc-key        publish your encryption key (signed by your identity key),
//                                 and its ML-KEM-768 half for quantum-safe boxes (pq_key)
//   GET  /api/boards/:id/keys     your boxes for a channel, who can see it, and whether
//                                 it needs a new generation (someone lost access)
//   POST /api/boards/:id/keys     start the next generation, with a box for each member
//   GET  /api/e2ee/pending        members missing generations you hold (newcomers)
//   POST /api/e2ee/boxes          boxes you've made for them
//
// Every change is announced as {"type":"e2ee_changed"} so online apps share
// keys with whoever needs them.
//
// Quantum-safe boxes: apps seal channel keys with X25519 and ML-KEM-768
// together (the app's pqcrypt.go), so the boxes kept here can't be opened
// later by a quantum computer. The server only stores and hands out the
// ML-KEM key; apps check its signature themselves, and only seal for
// members who have one. A box is bigger now (about 1.5 KB of base64).
//
// Quantum-safe signatures (the app's pqsign.go): with its encryption keys
// an app publishes its ML-DSA-65 key (pq_id), its identity key's signature
// over it (pq_id_bind) and the ML-DSA key's signature over everything
// (pq_id_sig); and each box it seals carries its ML-DSA signature (pq).
// The server checks the Ed25519 part and the sizes, and stores the rest
// as it is — apps check the ML-DSA signatures themselves.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::Deserialize;
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::{access::Visible, db, state::AppState};

type ApiErr = (StatusCode, Json<serde_json::Value>);

fn err(code: StatusCode, msg: &str) -> ApiErr {
    (code, Json(serde_json::json!({ "error": msg })))
}
fn dberr() -> ApiErr { err(StatusCode::INTERNAL_SERVER_ERROR, "DB error") }
fn bad(msg: &str) -> ApiErr { err(StatusCode::BAD_REQUEST, msg) }

/// What an identity key signs to vouch for an encryption key (must match
/// encKeyMessage in the app).
const ENC_KEY_CONTEXT: &[u8] = b"chriscord-e2ee-v1/enc-key\x00";
/// What an identity key signs to vouch for its X25519 and ML-KEM keys
/// together (must match encBundleMessage and pqSuite in the app).
const ENC_BUNDLE_CONTEXT: &[u8] =
    b"chriscord-e2ee-v2/enc-bundle\x00x25519+mlkem768+hkdf-sha256+chacha20poly1305\x00";
/// An ML-KEM-768 public (encapsulation) key, in bytes.
const MLKEM768_KEY_LEN: usize = 1184;
/// ML-DSA-65 (FIPS 204) sizes, and the most their base64 may be.
const MLDSA65_KEY_LEN: usize = 1952;
const MAX_PQ_SIG_B64: usize = 4416; // 3309 bytes → 4412 base64
const PQ_ID_BIND_CONTEXT: &[u8] = b"chriscord-pqid-v1/bind\x00ed25519+mldsa65\x00";
/// Most boxes in one request, and the most one box may be (base64): a
/// hybrid box ("pq1:" + ML-KEM ciphertext, nonce, sealed key) is about
/// 1540 characters; an older X25519-only one about 100.
const MAX_BOXES: usize = 5000;
const MAX_BOX_LEN: usize = 2048;
/// Most entries one /api/e2ee/pending answer lists (the app asks again).
const MAX_PENDING: usize = 1000;

pub async fn init(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS user_enc_keys (
            public_key TEXT PRIMARY KEY,   -- identity key (hex, lowercase)
            enc_key    TEXT NOT NULL,      -- X25519 encryption key (hex)
            sig        TEXT NOT NULL       -- identity key's signature over it (hex)
        )",
    ).execute(pool).await?;
    // The ML-KEM-768 half (hex) and the identity key's signature over both
    // keys together. Added to existing databases; NULL until the member's
    // app publishes one.
    for col in ["pq_key", "pq_sig", "pq_id", "pq_id_bind", "pq_id_sig"] {
        let has = sqlx::query("SELECT 1 FROM pragma_table_info('user_enc_keys') WHERE name = ?")
            .bind(col).fetch_optional(pool).await?.is_some();
        if !has {
            sqlx::query(&format!("ALTER TABLE user_enc_keys ADD COLUMN {col} TEXT")).execute(pool).await?;
        }
    }
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS channel_keys (
            board_id   TEXT NOT NULL,
            generation INTEGER NOT NULL,
            created_by TEXT NOT NULL,      -- identity key of whoever made it
            created_at TEXT NOT NULL,
            PRIMARY KEY (board_id, generation)
        )",
    ).execute(pool).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS channel_key_boxes (
            board_id   TEXT NOT NULL,
            generation INTEGER NOT NULL,
            recipient  TEXT NOT NULL,      -- identity key it's sealed for
            sender     TEXT NOT NULL,      -- identity key of whoever sealed it
            box        TEXT NOT NULL,      -- base64
            PRIMARY KEY (board_id, generation, recipient)
        )",
    ).execute(pool).await?;
    // The sealer's ML-DSA signature over the box (base64); NULL from older apps.
    let has = sqlx::query("SELECT 1 FROM pragma_table_info('channel_key_boxes') WHERE name = 'pq'")
        .fetch_optional(pool).await?.is_some();
    if !has {
        sqlx::query("ALTER TABLE channel_key_boxes ADD COLUMN pq TEXT").execute(pool).await?;
    }
    Ok(())
}

/// The signed-in member: (username, identity key).
async fn me(h: &HeaderMap, s: &AppState) -> Result<(String, String), ApiErr> {
    let token = h.get("X-Session-Token").and_then(|v| v.to_str().ok()).unwrap_or("");
    let user = db::verify_token(&s.pool, token).await.map_err(|_| dberr())?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let row = sqlx::query("SELECT public_key FROM users WHERE username = ?")
        .bind(&user).fetch_optional(&s.pool).await.map_err(|_| dberr())?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let key: String = row.get("public_key");
    Ok((user, key.to_lowercase()))
}

/// A member's published encryption keys.
#[derive(Clone, Default)]
struct EncKeys {
    enc_key: Option<String>,
    sig:     Option<String>,
    pq_key:  Option<String>,
    pq_sig:  Option<String>,
    pq_id:      Option<String>,
    pq_id_bind: Option<String>,
    pq_id_sig:  Option<String>,
}

#[derive(Clone)]
struct Member {
    username:   String,
    public_key: String,
    enc_key:    Option<String>,
    sig:        Option<String>,
    pq_key:     Option<String>,
    pq_sig:     Option<String>,
    pq_id:      Option<String>,
    pq_id_bind: Option<String>,
    pq_id_sig:  Option<String>,
}

impl Member {
    fn new(username: String, public_key: String, k: EncKeys) -> Self {
        Member { username, public_key, enc_key: k.enc_key, sig: k.sig, pq_key: k.pq_key, pq_sig: k.pq_sig,
            pq_id: k.pq_id, pq_id_bind: k.pq_id_bind, pq_id_sig: k.pq_id_sig }
    }

    fn json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "username": self.username, "public_key": self.public_key,
            "enc_key": self.enc_key, "sig": self.sig,
            "pq_key": self.pq_key, "pq_sig": self.pq_sig,
        });
        if let (Some(id), Some(bind), Some(sig)) = (&self.pq_id, &self.pq_id_bind, &self.pq_id_sig) {
            v["pq_id"] = id.clone().into();
            v["pq_id_bind"] = bind.clone().into();
            v["pq_id_sig"] = sig.clone().into();
        }
        v
    }
}

/// Everyone on the server, with their encryption keys where published.
async fn all_members(pool: &SqlitePool) -> Vec<Member> {
    let enc = enc_keys(pool).await;
    sqlx::query("SELECT username, public_key FROM users").fetch_all(pool).await.unwrap_or_default()
        .iter().map(|r| {
            let public_key = r.get::<String, _>("public_key").to_lowercase();
            let k = enc.get(&public_key).cloned().unwrap_or_default();
            Member::new(r.get("username"), public_key, k)
        }).collect()
}

/// identity key → its encryption keys, including people who've since left
/// (their old boxes still name them as the sender).
async fn enc_keys(pool: &SqlitePool) -> HashMap<String, EncKeys> {
    sqlx::query("SELECT public_key, enc_key, sig, pq_key, pq_sig, pq_id, pq_id_bind, pq_id_sig FROM user_enc_keys").fetch_all(pool).await.unwrap_or_default()
        .iter().map(|r| (r.get::<String, _>("public_key"), EncKeys {
            enc_key: Some(r.get("enc_key")),
            sig:     Some(r.get("sig")),
            pq_key:  r.get("pq_key"),
            pq_sig:  r.get("pq_sig"),
            pq_id:      r.get("pq_id"),
            pq_id_bind: r.get("pq_id_bind"),
            pq_id_sig:  r.get("pq_id_sig"),
        }))
        .collect()
}

/// What each member can see (None = everything), worked out once per request.
async fn visibility(pool: &SqlitePool, members: &[Member]) -> HashMap<String, Option<Visible>> {
    let mut out = HashMap::new();
    for m in members {
        out.insert(m.username.clone(), crate::access::visible_for(pool, &m.username).await);
    }
    out
}

/// The key for status blobs (online/away/invisible and what game — see
/// ws.rs "presence"): one for the whole server, so every member counts as
/// seeing it, and it's replaced when someone leaves, like a channel's.
pub const PRESENCE_KEY_ID: &str = "@presence";

fn sees(vis: &HashMap<String, Option<Visible>>, username: &str, board_id: &str) -> bool {
    if board_id == PRESENCE_KEY_ID {
        return vis.contains_key(username);
    }
    match vis.get(username) {
        Some(Some(v)) => v.boards.contains(board_id),
        Some(None) => true,
        None => false,
    }
}

async fn board_exists(pool: &SqlitePool, board_id: &str) -> bool {
    if board_id == PRESENCE_KEY_ID { return true; }
    sqlx::query("SELECT 1 FROM boards WHERE id = ?").bind(board_id)
        .fetch_optional(pool).await.ok().flatten().is_some()
}

pub(crate) async fn latest_generation(pool: &SqlitePool, board_id: &str) -> i64 {
    sqlx::query("SELECT COALESCE(MAX(generation), 0) AS g FROM channel_keys WHERE board_id = ?")
        .bind(board_id).fetch_one(pool).await.map(|r| r.get::<i64, _>("g")).unwrap_or(0)
}

fn changed(s: &AppState, board_id: Option<&str>) {
    let _ = s.tx.send(serde_json::json!({ "type": "e2ee_changed", "board_id": board_id }).to_string());
}

// ── PUT /api/e2ee/enc-key ─────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct EncKeyReq {
    enc_key: String,
    sig:     String,
    /// ML-KEM-768 key (hex) and the identity key's signature over both keys
    /// (ENC_BUNDLE_CONTEXT): left out by older apps and plugins.
    #[serde(default)]
    pq_key:  Option<String>,
    #[serde(default)]
    pq_sig:  Option<String>,
    /// ML-DSA-65 key (base64), the identity key's signature over it (hex),
    /// and the ML-DSA key's own signature (base64): newer apps only.
    #[serde(default)]
    pq_id:      Option<String>,
    #[serde(default)]
    pq_id_bind: Option<String>,
    #[serde(default)]
    pq_id_sig:  Option<String>,
}

pub async fn put_enc_key(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(b): Json<EncKeyReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let (_user, my_key) = me(&headers, &s).await?;
    let enc = hex::decode(&b.enc_key).map_err(|_| bad("Invalid encryption key"))?;
    let sig = hex::decode(&b.sig).map_err(|_| bad("Invalid signature"))?;
    if enc.len() != 32 { return Err(bad("Invalid encryption key")); }
    let id = hex::decode(&my_key).map_err(|_| bad("Invalid identity key"))?;
    let vk = VerifyingKey::from_bytes(id.as_slice().try_into().map_err(|_| bad("Invalid identity key"))?)
        .map_err(|_| bad("Invalid identity key"))?;
    let sig = Signature::from_slice(&sig).map_err(|_| bad("Invalid signature"))?;
    let mut msg = ENC_KEY_CONTEXT.to_vec();
    msg.extend_from_slice(&enc);
    vk.verify(&msg, &sig).map_err(|_| bad("The signature doesn't match your identity key"))?;

    // The ML-KEM half, if sent: both or neither, the right size, and signed
    // together with the X25519 key.
    let pq: Option<(String, String)> = match (&b.pq_key, &b.pq_sig) {
        (None, None) => None,
        (Some(k), Some(sg)) => {
            let ek = hex::decode(k).map_err(|_| bad("Invalid ML-KEM key"))?;
            if ek.len() != MLKEM768_KEY_LEN { return Err(bad("Invalid ML-KEM key")); }
            let pq_sig = Signature::from_slice(&hex::decode(sg).map_err(|_| bad("Invalid signature"))?)
                .map_err(|_| bad("Invalid signature"))?;
            let mut bundle = ENC_BUNDLE_CONTEXT.to_vec();
            bundle.extend_from_slice(&enc);
            bundle.extend_from_slice(&ek);
            vk.verify(&bundle, &pq_sig).map_err(|_| bad("The ML-KEM key's signature doesn't match your identity key"))?;
            Some((hex::encode(&ek), sg.to_lowercase()))
        }
        _ => return Err(bad("pq_key and pq_sig go together")),
    };

    // The ML-DSA key, if sent: all three parts, the right sizes, and bound
    // to the identity key by its signature. (Its own signature the apps
    // check.) Only with an ML-KEM key, which it vouches for too.
    let pq_id: Option<(String, String, String)> = match (&b.pq_id, &b.pq_id_bind, &b.pq_id_sig) {
        (None, None, None) => None,
        (Some(id64), Some(bind), Some(sig64)) if pq.is_some() => {
            use base64::Engine;
            let key = base64::engine::general_purpose::STANDARD.decode(id64).map_err(|_| bad("Invalid ML-DSA key"))?;
            if key.len() != MLDSA65_KEY_LEN { return Err(bad("Invalid ML-DSA key")); }
            if sig64.len() > MAX_PQ_SIG_B64 || base64::engine::general_purpose::STANDARD.decode(sig64).is_err() {
                return Err(bad("Invalid ML-DSA signature"));
            }
            let bind_sig = Signature::from_slice(&hex::decode(bind).map_err(|_| bad("Invalid signature"))?)
                .map_err(|_| bad("Invalid signature"))?;
            let mut m = PQ_ID_BIND_CONTEXT.to_vec();
            m.extend_from_slice(&id);
            m.extend_from_slice(&key);
            vk.verify(&m, &bind_sig).map_err(|_| bad("The ML-DSA key's signature doesn't match your identity key"))?;
            Some((id64.clone(), bind.to_lowercase(), sig64.clone()))
        }
        _ => return Err(bad("pq_id, pq_id_bind and pq_id_sig go together, with pq_key")),
    };

    let enc_hex = hex::encode(&enc);
    let existing = sqlx::query("SELECT enc_key, pq_key, pq_id FROM user_enc_keys WHERE public_key = ?")
        .bind(&my_key).fetch_optional(&s.pool).await.map_err(|_| dberr())?
        .map(|r| (r.get::<String, _>("enc_key"), r.get::<Option<String>, _>("pq_key"), r.get::<Option<String>, _>("pq_id")));
    if let Some((old_enc, old_pq, old_id)) = &existing {
        // Already have it — and an older app of the same account (no ML-KEM
        // or ML-DSA key) doesn't take away the ones a newer app published.
        if *old_enc == enc_hex && (pq.is_none() || pq.as_ref().map(|p| &p.0) == old_pq.as_ref())
            && (pq_id.is_none() || pq_id.as_ref().map(|p| &p.0) == old_id.as_ref()) {
            return Ok(Json(serde_json::json!({ "ok": true })));
        }
        if pq.is_none() && old_pq.is_some() && *old_enc == enc_hex {
            return Ok(Json(serde_json::json!({ "ok": true })));
        }
    }
    let (pq_key, pq_sig) = match pq {
        Some((k, sg)) => (Some(k), Some(sg)),
        None => (None, None),
    };
    // An app that sends no ML-DSA key (older) keeps the one already stored.
    let (pq_id, pq_id_bind, pq_id_sig) = match pq_id {
        Some((a, b2, c)) => (Some(a), Some(b2), Some(c)),
        None => match sqlx::query("SELECT pq_id, pq_id_bind, pq_id_sig FROM user_enc_keys WHERE public_key = ? AND pq_key IS ?")
            .bind(&my_key).bind(&pq_key).fetch_optional(&s.pool).await.map_err(|_| dberr())? {
            Some(r) => (r.get("pq_id"), r.get("pq_id_bind"), r.get("pq_id_sig")),
            None => (None, None, None),
        },
    };
    sqlx::query("INSERT OR REPLACE INTO user_enc_keys (public_key, enc_key, sig, pq_key, pq_sig, pq_id, pq_id_bind, pq_id_sig) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(&my_key).bind(&enc_hex).bind(b.sig.to_lowercase()).bind(pq_key).bind(pq_sig)
        .bind(pq_id).bind(pq_id_bind).bind(pq_id_sig)
        .execute(&s.pool).await.map_err(|_| dberr())?;
    changed(&s, None); // others can now share channel keys with them
    // A plugin's first key (its first start): apps can only open its lanes
    // with it, so they load the plugin list again.
    if crate::plugins::is_plugin_key(&s.pool, &my_key).await { crate::plugins::announce(&s); }
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ── GET /api/boards/:id/keys ──────────────────────────────────────────────────

pub async fn get_keys(
    headers: HeaderMap,
    Path(board_id): Path<String>,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let (user, my_key) = me(&headers, &s).await?;
    if board_id != PRESENCE_KEY_ID { crate::access::require_board(&s.pool, &user, &board_id).await?; }
    if !board_exists(&s.pool, &board_id).await { return Err(err(StatusCode::NOT_FOUND, "Channel not found")); }

    let all = all_members(&s.pool).await;
    let vis = visibility(&s.pool, &all).await;
    let members: Vec<&Member> = all.iter().filter(|m| sees(&vis, &m.username, &board_id)).collect();
    let member_keys: HashSet<&str> = members.iter().map(|m| m.public_key.as_str()).collect();

    let latest = latest_generation(&s.pool, &board_id).await;
    // Someone who has the newest generation can't see the channel any more
    // (kicked, banned, a role or channel change): it needs a new one.
    let holders = sqlx::query("SELECT recipient FROM channel_key_boxes WHERE board_id = ? AND generation = ?")
        .bind(&board_id).bind(latest).fetch_all(&s.pool).await.map_err(|_| dberr())?;
    let rotate = holders.iter().any(|r| !member_keys.contains(r.get::<String, _>("recipient").as_str()));

    let enc = enc_keys(&s.pool).await;
    let names: HashMap<&str, &str> = all.iter().map(|m| (m.public_key.as_str(), m.username.as_str())).collect();
    let boxes: Vec<serde_json::Value> = sqlx::query(
        "SELECT generation, sender, box, pq FROM channel_key_boxes WHERE board_id = ? AND recipient = ? ORDER BY generation",
    ).bind(&board_id).bind(&my_key).fetch_all(&s.pool).await.map_err(|_| dberr())?
        .iter().map(|r| {
            let sender: String = r.get("sender");
            let k = enc.get(&sender).cloned().unwrap_or_default();
            let username = names.get(sender.as_str()).copied().unwrap_or("").to_string();
            serde_json::json!({
                "generation": r.get::<i64, _>("generation"),
                "box": r.get::<String, _>("box"),
                "pq": r.get::<Option<String>, _>("pq"),
                "sender": Member::new(username, sender, k).json(),
            })
        }).collect();

    Ok(Json(serde_json::json!({
        "latest": latest,
        "rotate": rotate,
        "boxes": boxes,
        "members": members.iter().map(|m| m.json()).collect::<Vec<_>>(),
    })))
}

// ── POST /api/boards/:id/keys ─────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct BoxIn {
    recipient: String,
    #[serde(rename = "box")]
    sealed: String,
    /// The sealer's ML-DSA signature over it (base64; newer apps).
    #[serde(default)]
    pq: Option<String>,
}

fn pq_ok(pq: &Option<String>) -> bool { pq.as_ref().map_or(true, |p| p.len() <= MAX_PQ_SIG_B64) }

#[derive(Deserialize)]
pub struct NewGenerationReq {
    generation: i64,
    boxes: Vec<BoxIn>,
}

pub async fn new_generation(
    headers: HeaderMap,
    Path(board_id): Path<String>,
    State(s): State<Arc<AppState>>,
    Json(b): Json<NewGenerationReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let (user, my_key) = me(&headers, &s).await?;
    if board_id != PRESENCE_KEY_ID { crate::access::require_board(&s.pool, &user, &board_id).await?; }
    if !board_exists(&s.pool, &board_id).await { return Err(err(StatusCode::NOT_FOUND, "Channel not found")); }
    if b.boxes.len() > MAX_BOXES || b.boxes.iter().any(|x| x.sealed.len() > MAX_BOX_LEN || !pq_ok(&x.pq)) {
        return Err(bad("Too many or too large keys"));
    }
    if !b.boxes.iter().any(|x| x.recipient.to_lowercase() == my_key) {
        return Err(bad("A new key has to include a copy for you"));
    }
    let latest = latest_generation(&s.pool, &board_id).await;
    if b.generation != latest + 1 {
        return Err(err(StatusCode::CONFLICT, "This channel's key just changed — try again"));
    }

    let all = all_members(&s.pool).await;
    let vis = visibility(&s.pool, &all).await;
    // Only members who can see the channel and have published a key.
    let allowed: HashSet<&str> = all.iter()
        .filter(|m| m.enc_key.is_some() && sees(&vis, &m.username, &board_id))
        .map(|m| m.public_key.as_str()).collect();

    let mut tx = s.pool.begin().await.map_err(|_| dberr())?;
    // The primary key makes this fail if someone else made this generation first.
    let made = sqlx::query("INSERT INTO channel_keys (board_id, generation, created_by, created_at) VALUES (?, ?, ?, ?)")
        .bind(&board_id).bind(b.generation).bind(&my_key).bind(chrono::Utc::now().to_rfc3339())
        .execute(&mut *tx).await;
    if made.is_err() {
        return Err(err(StatusCode::CONFLICT, "This channel's key just changed — try again"));
    }
    let mut count = 0;
    for x in &b.boxes {
        let recipient = x.recipient.to_lowercase();
        if !allowed.contains(recipient.as_str()) { continue; }
        sqlx::query("INSERT OR IGNORE INTO channel_key_boxes (board_id, generation, recipient, sender, box, pq) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&board_id).bind(b.generation).bind(&recipient).bind(&my_key).bind(&x.sealed).bind(&x.pq)
            .execute(&mut *tx).await.map_err(|_| dberr())?;
        count += 1;
    }
    tx.commit().await.map_err(|_| dberr())?;
    tracing::info!("e2ee: {user} started key generation {} for board {board_id} ({count} member(s))", b.generation);
    changed(&s, Some(board_id.as_str()));
    Ok(Json(serde_json::json!({ "ok": true, "generation": b.generation })))
}

// ── GET /api/e2ee/pending ─────────────────────────────────────────────────────

pub async fn pending(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let (user, my_key) = me(&headers, &s).await?;
    // The generations I hold, per board.
    let mut mine: HashMap<String, Vec<i64>> = HashMap::new();
    for r in sqlx::query("SELECT board_id, generation FROM channel_key_boxes WHERE recipient = ?")
        .bind(&my_key).fetch_all(&s.pool).await.map_err(|_| dberr())? {
        mine.entry(r.get("board_id")).or_default().push(r.get("generation"));
    }
    if mine.is_empty() {
        return Ok(Json(serde_json::json!({ "pending": [] })));
    }
    let all = all_members(&s.pool).await;
    let vis = visibility(&s.pool, &all).await;

    let mut out: Vec<serde_json::Value> = Vec::new();
    'boards: for (board_id, gens) in &mine {
        if !sees(&vis, &user, board_id) { continue; }
        let have: HashSet<(i64, String)> = sqlx::query("SELECT generation, recipient FROM channel_key_boxes WHERE board_id = ?")
            .bind(board_id).fetch_all(&s.pool).await.map_err(|_| dberr())?
            .iter().map(|r| (r.get::<i64, _>("generation"), r.get::<String, _>("recipient"))).collect();
        for m in all.iter().filter(|m| m.enc_key.is_some() && sees(&vis, &m.username, board_id)) {
            for g in gens {
                if !have.contains(&(*g, m.public_key.clone())) {
                    out.push(serde_json::json!({ "board_id": board_id, "generation": g, "recipient": m.json() }));
                    if out.len() >= MAX_PENDING { break 'boards; }
                }
            }
        }
    }
    Ok(Json(serde_json::json!({ "pending": out })))
}

// ── POST /api/e2ee/boxes ──────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct PendingBox {
    board_id:   String,
    generation: i64,
    recipient:  String,
    #[serde(rename = "box")]
    sealed: String,
    #[serde(default)]
    pq: Option<String>,
}

#[derive(Deserialize)]
pub struct BoxesReq {
    boxes: Vec<PendingBox>,
}

pub async fn add_boxes(
    headers: HeaderMap,
    State(s): State<Arc<AppState>>,
    Json(b): Json<BoxesReq>,
) -> Result<Json<serde_json::Value>, ApiErr> {
    let (user, my_key) = me(&headers, &s).await?;
    if b.boxes.len() > MAX_BOXES { return Err(bad("Too many keys at once")); }
    let all = all_members(&s.pool).await;
    let vis = visibility(&s.pool, &all).await;
    let by_key: HashMap<&str, &Member> = all.iter().map(|m| (m.public_key.as_str(), m)).collect();

    let mut added = 0;
    let mut boards: HashSet<String> = HashSet::new();
    for x in &b.boxes {
        if x.sealed.len() > MAX_BOX_LEN || !pq_ok(&x.pq) || !sees(&vis, &user, &x.board_id) { continue; }
        // Only someone who holds that generation can pass it on.
        let holds = sqlx::query("SELECT 1 FROM channel_key_boxes WHERE board_id = ? AND generation = ? AND recipient = ?")
            .bind(&x.board_id).bind(x.generation).bind(&my_key)
            .fetch_optional(&s.pool).await.map_err(|_| dberr())?.is_some();
        if !holds { continue; }
        // And only to someone who can see the channel and has published a key.
        let recipient = x.recipient.to_lowercase();
        let Some(m) = by_key.get(recipient.as_str()) else { continue };
        if m.enc_key.is_none() || !sees(&vis, &m.username, &x.board_id) { continue; }
        let r = sqlx::query("INSERT OR IGNORE INTO channel_key_boxes (board_id, generation, recipient, sender, box, pq) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(&x.board_id).bind(x.generation).bind(&recipient).bind(&my_key).bind(&x.sealed).bind(&x.pq)
            .execute(&s.pool).await.map_err(|_| dberr())?;
        if r.rows_affected() > 0 {
            added += 1;
            boards.insert(x.board_id.clone());
        }
    }
    if added > 0 {
        tracing::info!("e2ee: {user} shared {added} channel key(s)");
        for board_id in &boards { changed(&s, Some(board_id.as_str())); }
    }
    Ok(Json(serde_json::json!({ "ok": true, "added": added })))
}
