mod access;
mod bots;
mod build_info;
mod channel_keys;
mod admin;
mod invites;
mod layout;
mod manage;
mod auth;
mod db;
mod departures;
mod emojis;
mod stickers;
mod files;
mod hosting;
mod imports;
mod messages;
mod pfp;
mod profile;
mod preview;
mod rooms;
mod plugins;
mod roster;
mod sandbox;
mod tarfile;
mod search_sync;
mod state;
mod tls;
mod utils;
mod voice;
mod roles;
mod ws;
mod zipfile;
mod zips;

use axum::{
    extract::DefaultBodyLimit,
    routing::{delete, get, patch, post, put},
    Router,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;

use state::AppState;

const USAGE: &str = "\
chriscord-server — self-hosted chat server

USAGE:
    chriscord-server [--data-dir DIR] [--port PORT] [COMMAND]

COMMANDS:
    (none)             Run the server (port 7070 unless --port, TCP + UDP)
    owner-key          Print the owner key (for the admin panel) and exit
    reset-owner-key    Make a new owner key, print it, and exit — the old one
                       stops working once the server restarts
    tls-fingerprint    Print the fingerprint of this server's TLS certificate
                       (what apps pin, and what invite links carry) and exit
    help               Show this

DATA DIRECTORY:
    Where the database, uploads, profile pictures and server images live.
    --data-dir DIR, or the CHRISCORD_DATA_DIR environment variable, or else
    the current directory. The systemd unit uses /var/lib/chriscord.

    sudo -u chriscord chriscord-server --data-dir /var/lib/chriscord owner-key

PORT:
    --port PORT, or CHRISCORD_PORT, else 7070. Used for both chat (TCP) and
    voice (UDP). More servers on the same machine: see Hosted servers in
    the admin panel.

ENCRYPTION (HTTPS):
    On by default, on the same port, with a certificate the server makes
    for itself (tls/ in the data directory) that apps pin. Settings, in the
    environment or /etc/chriscord/chriscord.env:
      CHRISCORD_TLS_CERT, CHRISCORD_TLS_KEY   your own certificate (PEM)
      CHRISCORD_TLS=off                       a reverse proxy does TLS
      CHRISCORD_PUBLIC_HOSTS=a.example,b      this server's names (with a proxy)
      CHRISCORD_ALLOW_HTTP=0                  refuse plain HTTP (once apps update)
      CHRISCORD_REQUIRE_JOIN_V2=1             refuse the old sign-in signature
";

/// Moves into the data directory (everything the server stores uses paths
/// relative to it) and returns the command, if any.
fn parse_args() -> Option<String> {
    let mut args = std::env::args().skip(1);
    let mut data_dir = std::env::var("CHRISCORD_DATA_DIR").ok().filter(|d| !d.is_empty());
    let mut port = std::env::var("CHRISCORD_PORT").ok().filter(|p| !p.is_empty());
    let mut command = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data-dir" => data_dir = Some(args.next().unwrap_or_else(|| { eprintln!("--data-dir needs a directory"); std::process::exit(2) })),
            "--port" => port = Some(args.next().unwrap_or_else(|| { eprintln!("--port needs a number"); std::process::exit(2) })),
            "-h" | "--help" | "help" => { print!("{USAGE}"); std::process::exit(0) }
            c if command.is_none() && !c.starts_with('-') => command = Some(c.to_string()),
            other => { eprintln!("Unknown argument: {other}\n\n{USAGE}"); std::process::exit(2) }
        }
    }
    if let Some(p) = port {
        match p.trim().parse::<u16>() {
            Ok(n) if n > 0 => utils::set_port(n),
            _ => { eprintln!("Not a port number: {p}"); std::process::exit(2) }
        }
    }
    if let Some(dir) = data_dir {
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::env::set_current_dir(&dir)) {
            eprintln!("Can't use data directory {dir}: {e}");
            std::process::exit(1);
        }
    }
    command
}

#[tokio::main]
async fn main() {
    // rustls has two crypto backends built in here: ring (reqwest's) and
    // aws-lc-rs (tls.rs's, for ML-KEM). With both, anything that sets up TLS
    // without naming one — reqwest's link previews, WebRTC's DTLS in calls —
    // panics unless the process picks a default first. aws-lc-rs: it's a
    // superset, and the one with the quantum-safe key exchange.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let command = parse_args();
    // Colours only in a terminal — not in the systemd journal.
    use std::io::IsTerminal;
    let interactive = std::io::stdout().is_terminal();
    // Logs go to stderr, so a command like `owner-key` prints only the key
    // on stdout (handy for scripts); systemd's journal collects both.
    tracing_subscriber::fmt().with_ansi(std::io::stderr().is_terminal()).with_writer(std::io::stderr).init();

    if command.is_some() { refuse_root_in_service_dir(); }
    // Before anything is served (and after moving into the data directory,
    // where a made certificate lives).
    let tls = tls::init();
    if command.as_deref() == Some("tls-fingerprint") {
        if tls.fingerprint.is_empty() {
            eprintln!("TLS is off here (CHRISCORD_TLS=off): a proxy in front has the certificate.");
            std::process::exit(1);
        }
        println!("{}", tls.fingerprint);
        return;
    }
    let pool = db::init().await.expect("Failed to initialize database");

    // One-off commands: answer and exit without starting the server.
    match command.as_deref() {
        None => {}
        Some("owner-key") => {
            let key = db::get_or_create_config(&pool, "owner_key", || utils::generate_hex(32))
                .await.expect("Failed to load owner key");
            println!("{key}");
            return;
        }
        Some("reset-owner-key") => {
            let key = utils::generate_hex(32);
            sqlx::query("INSERT INTO config (key, value) VALUES ('owner_key', ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
                .bind(&key).execute(&pool).await.expect("Failed to save the new owner key");
            println!("{key}");
            eprintln!("New owner key saved. Restart the server for it to take effect (e.g. sudo systemctl restart chriscord).");
            return;
        }
        Some(other) => { eprintln!("Unknown command: {other}\n\n{USAGE}"); std::process::exit(2) }
    }

    pfp::migrate_to_key_names(&pool).await; // pfps/<username>.* → pfps/<public key>.*
    roles::init(&pool).await.expect("Failed to set up roles");
    access::init(&pool).await.expect("Failed to set up channel access");
    invites::init(&pool).await.expect("Failed to set up invites");
    layout::init(&pool).await.expect("Failed to set up channel ordering");
    emojis::init(&pool).await.expect("Failed to set up custom emoji");
    stickers::init(&pool).await.expect("Failed to set up stickers");
    channel_keys::init(&pool).await.expect("Failed to set up message encryption keys");
    imports::init(&pool).await.expect("Failed to set up imported history");
    bots::init(&pool).await.expect("Failed to set up bots");
    plugins::init(&pool).await.expect("Failed to set up plugins");
    roster::init(&pool).await.expect("Failed to set up the member list");
    departures::init(&pool).await.expect("Failed to set up the list of who's left");
    search_sync::init(&pool).await.expect("Failed to set up search");
    hosting::init(&pool).await.expect("Failed to set up hosted servers");
    ws::init_moderation(&pool).await.expect("Failed to set up voice moderation");
    zips::clear_leftovers(); // "Download all" zips from before a restart

    let owner_key =
        db::get_or_create_config(&pool, "owner_key", || utils::generate_hex(32))
            .await.expect("Failed to load owner key");

    db::get_or_create_config(&pool, "server_key", || utils::generate_hex(8))
        .await.expect("Failed to load server key");

    let (tx, _) = broadcast::channel::<String>(1024);

    let state = Arc::new(AppState {
        pool,
        owner_key: owner_key.clone(),
        tx,
        online:     Mutex::new(HashMap::new()),
        presence: Mutex::new(HashMap::new()),
        challenges: Mutex::new(HashMap::new()),
        voice:      Mutex::new(HashMap::new()),
        voice_status: Mutex::new(HashMap::new()),
        voice_reconnecting: Mutex::new(HashMap::new()),
        voice_runtime: voice::VoiceRuntime::new().await,
        file_links: Mutex::new(HashMap::new()),
        zips: zips::Zips::new(),
        hosting: hosting::Hosting::new(),
        plugins: plugins::Plugins::new(),
    });
    let state_for_shutdown = state.clone();
    let port = utils::port();

    if interactive {
        println!();
        println!("  ╔══════════════════════════════════════════╗");
        println!("  ║         C H R I S C O R D                ║");
        println!("  ╠══════════════════════════════════════════╣");
        println!("  ║  Owner key : {}  ║", &owner_key);
        println!("  ║  Admin UI  : {:<28}║", format!("http://0.0.0.0:{port}/admin"));
        println!("  ║  Port      : {:<28}║", format!("{port} (TCP + UDP)"));
        println!("  ╚══════════════════════════════════════════╝");
        println!();
    } else {
        // Running as a service: the key stays out of the logs. Ask for it
        // with the owner-key command instead.
        let dir = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
        tracing::info!("data directory: {dir}");
        tracing::info!("owner key: run `chriscord-server --data-dir {dir} owner-key` to see it");
    }

    let app = Router::new()
        .route("/admin",                get(admin::admin_ui))
        .route("/api/admin/info",       get(admin::get_admin_info))
        .route("/api/admin/settings",   post(admin::update_settings))
        .route("/api/admin/storage",    get(admin::storage))
        .route("/api/admin/rooms",      get(admin::list_rooms_admin).post(admin::create_room))
        .route("/api/admin/rooms/:id",  delete(admin::delete_room).patch(admin::rename_room))
        .route("/api/admin/boards",     post(admin::create_board))
        .route("/api/admin/boards/:id", delete(admin::delete_board).patch(admin::rename_board))
        // Managing the server from the app, for roles that allow it (manage.rs)
        .route("/api/manage/server",    get(manage::get_server).put(manage::put_server))
        .route("/api/manage/server/icon",   post(manage::put_icon).delete(manage::delete_icon)
            .layer(DefaultBodyLimit::max(9 << 20)))
        .route("/api/manage/server/banner", post(manage::put_banner).delete(manage::delete_banner)
            .layer(DefaultBodyLimit::max(9 << 20)))
        .route("/api/manage/theme",     get(manage::get_theme).put(manage::put_theme))
        .route("/api/manage/theme/background", post(manage::put_theme_bg).delete(manage::delete_theme_bg)
            .layer(DefaultBodyLimit::max(9 << 20)))
        .route("/api/manage/storage",   get(manage::storage))
        .route("/api/manage/uploads",   put(manage::put_uploads))
        .route("/api/manage/imported",  get(manage::imported))
        .route("/api/manage/imported/:source/:id/link",   post(manage::link))
        .route("/api/manage/imported/:source/:id/unlink", post(manage::unlink))
        .route("/api/manage/imported/:source/:id/requests/:public_key", delete(manage::deny))
        .route("/api/manage/channels",  get(manage::list))
        .route("/api/manage/rooms",     post(manage::create_room))
        .route("/api/manage/rooms/:id", patch(manage::edit_room).delete(manage::delete_room))
        .route("/api/manage/boards",    post(manage::create_board))
        .route("/api/manage/boards/:id", patch(manage::edit_board).delete(manage::delete_board))
        .route("/api/admin/banner",     post(admin::upload_banner).delete(admin::delete_banner)
            .layer(DefaultBodyLimit::max(9 << 20))) // banner uploads are up to 8 MB
        .route("/api/admin/members",    get(admin::list_members))
        .route("/api/admin/members/:username/kick", post(admin::kick_member))
        .route("/api/admin/owner",      post(admin::set_owner))
        .route("/api/admin/roles",      get(roles::admin_list).post(roles::admin_create))
        .route("/api/admin/access",     get(access::admin_get))
        .route("/api/admin/rooms/:id/access",  put(access::admin_set_room))
        .route("/api/admin/boards/:id/access", put(access::admin_set_board))
        .route("/api/admin/roles/order", post(roles::admin_order))
        .route("/api/admin/roles/:id",  put(roles::admin_update).delete(roles::admin_delete))
        .route("/api/admin/members/:username/roles", put(roles::admin_set_member_roles))
        .route("/api/roles",            get(roles::get_roles))
        .route("/api/layout/rooms",     put(layout::order_rooms))
        .route("/api/emojis",           get(emojis::list).post(emojis::upload)
            .layer(DefaultBodyLimit::disable())) // emoji images have no size limit
        .route("/api/emojis/:id",       get(emojis::image).patch(emojis::update).delete(emojis::remove))
        .route("/api/stickers",         get(stickers::list).post(stickers::upload)
            .layer(DefaultBodyLimit::disable())) // no size limit, like emoji
        .route("/api/stickers/:id",     get(stickers::image).patch(stickers::update).delete(stickers::remove))
        .route("/api/layout/boards/:id", put(layout::move_board))
        .route("/api/invites",          post(invites::create))
        .route("/invite/:code",         get(invites::landing))
        .route("/api/members/:username/kick", post(roles::kick_member))
        .route("/api/leave",            post(departures::leave))
        .route("/api/departed",         get(departures::list))
        // Bots (bots.rs).
        .route("/api/bots",             get(bots::list).post(bots::add))
        .route("/api/bots/revoke",      post(bots::revoke))
        .route("/api/bots/:public_key", put(bots::update).delete(bots::remove))
        .route("/api/admin/bans",       get(admin::list_bans))
        .route("/api/admin/bans/:public_key", delete(admin::unban))
        .route("/api/server/banner",    get(admin::serve_banner))
        .route("/api/admin/icon",       post(admin::upload_icon).delete(admin::delete_icon)
            .layer(DefaultBodyLimit::max(9 << 20)))
        .route("/api/server/icon",      get(admin::serve_icon))
        .route("/api/admin/theme",      get(admin::get_theme).post(admin::set_theme))
        .route("/api/admin/theme/background", post(admin::upload_theme_bg).delete(admin::delete_theme_bg)
            .layer(DefaultBodyLimit::max(9 << 20)))
        .route("/api/server/theme/background", get(admin::serve_theme_bg))
        .route("/api/info",             get(auth::server_info))
        .route("/api/challenge",        post(auth::challenge))
        .route("/api/join",             post(auth::join))
        .route("/api/rooms",            get(rooms::list_rooms))
        .route("/api/rooms/:id/boards", get(rooms::list_boards))
        .route("/api/boards/:id/messages",
            get(messages::get_messages).post(messages::post_message))
        .route("/api/boards/:id/messages/around/:message_id", get(messages::get_messages_around))
        .route("/api/search", get(messages::search_messages))
        .route("/api/search/scan", get(messages::search_scan)) // encrypted messages: the app matches
        .route("/api/search/changes", get(search_sync::changes)) // keeping the app's copy up to date
        .route("/api/search/authors", get(search_sync::authors)) // everyone who ever wrote, for from:
        .route("/api/messages/:id",
            patch(messages::edit_message).delete(messages::delete_message))
        .route("/api/boards/:id/pins",   get(messages::get_pins))
        // End-to-end encrypted messages: channel keys, sealed per member (channel_keys.rs).
        .route("/api/boards/:id/keys",  get(channel_keys::get_keys).post(channel_keys::new_generation))
        .route("/api/e2ee/enc-key",     put(channel_keys::put_enc_key))
        .route("/api/e2ee/pending",     get(channel_keys::pending))
        .route("/api/e2ee/boxes",       post(channel_keys::add_boxes))
        .route("/api/messages/:id/reactions", post(messages::react))
        .route("/api/messages/:id/pin",  put(messages::pin_message).delete(messages::unpin_message))
        .route("/api/upload", post(files::upload)
            .layer(DefaultBodyLimit::disable()))
        .route("/api/files/:filename",  get(files::serve_file))
        .route("/api/files/:filename/link", get(files::file_link))
        .route("/api/messages/:id/zip/link", get(zips::zip_link))
        .route("/api/zips/:file",       get(zips::serve_zip))
        .route("/api/pfp/:username",    get(pfp::serve_pfp))
        .route("/api/pfps",             get(pfp::pfp_index))
        .route("/api/profile/:username", get(profile::get_profile))
        .route("/api/banner/:username",  get(profile::serve_banner))
        .route("/api/preview",          get(preview::get_preview))
        .route("/ws",                   get(ws::ws_handler))
        // Importing history (imports.rs) and claiming it.
        .route("/api/admin/import/session",  post(imports::session))
        .route("/api/admin/import/authors",  post(imports::authors)
            .layer(DefaultBodyLimit::max(256 << 20))) // carries profile pictures
        .route("/api/admin/import/channel",  post(imports::channel))
        .route("/api/admin/import/channel/applied", post(imports::channel_applied))
        .route("/api/admin/import/existing", post(imports::existing))
        .route("/api/admin/import/messages", post(imports::messages)
            .layer(DefaultBodyLimit::max(64 << 20)))
        .route("/api/admin/imported",        get(imports::admin_list))
        .route("/api/admin/imported/:source/:id/link",   post(imports::admin_link))
        .route("/api/admin/imported/:source/:id/unlink", post(imports::admin_unlink))
        .route("/api/admin/imported/:source/:id/requests/:public_key", delete(imports::admin_deny))
        .route("/api/claims",                post(imports::request_claim))
        // More servers on this machine (hosting.rs).
        .route("/api/admin/hosting",         get(hosting::list).post(hosting::create))
        .route("/api/admin/hosting/:id",     patch(hosting::rename).delete(hosting::remove))
        .route("/api/admin/hosting/:id/start",   post(hosting::start))
        .route("/api/admin/hosting/:id/stop",    post(hosting::stop))
        .route("/api/admin/hosting/:id/restart", post(hosting::restart))
        .route("/api/admin/hosting/:id/owner-key", get(hosting::owner_key))
        // Plugins this server runs (plugins.rs).
        .route("/api/plugins",                 get(plugins::member_list))
        // The signed member list (roster.rs).
        .route("/api/roster",                  get(roster::get).post(roster::append))
        .route("/api/roster/proposals",        post(roster::propose))
        .route("/api/roster/proposals/:id",    delete(roster::withdraw))
        .route("/api/roster/proposals/:id/sign", post(roster::sign))
        .route("/api/roster/proposals/:id/reject", post(roster::reject))
        .route("/api/admin/roster",            delete(roster::reset))
        .route("/api/admin/plugins",           get(plugins::list))
        .route("/api/admin/plugins/upload",    post(plugins::upload)
            .layer(DefaultBodyLimit::max(plugins::MAX_UPLOAD)))
        .route("/api/admin/plugins/install",   post(plugins::install))
        .route("/api/admin/plugins/:id",       put(plugins::update).delete(plugins::remove))
        .route("/api/admin/plugins/:id/start",   post(plugins::start))
        .route("/api/admin/plugins/:id/stop",    post(plugins::stop))
        .route("/api/admin/plugins/:id/restart", post(plugins::restart))
        .route("/api/admin/plugins/:id/logs",    get(plugins::logs))
        .layer(axum::middleware::from_fn(bots::rate_limit)) // bots: 50 requests a second
        .layer(CorsLayer::permissive())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await.unwrap_or_else(|e| panic!("Failed to bind port {port}: {e}"));

    tracing::info!("chriscord-server {} listening on 0.0.0.0:{port}", build_info::describe());
    if tls.fingerprint.is_empty() {
        tracing::info!("TLS off (CHRISCORD_TLS=off): plain HTTP only — put a TLS proxy in front");
    } else {
        tracing::info!("TLS on (X25519MLKEM768 preferred), certificate fingerprint {}{}{}", tls.fingerprint,
            if tls.self_signed { " (made here; apps pin it)" } else { "" },
            if tls.allow_plain { " — plain HTTP still accepted (CHRISCORD_ALLOW_HTTP=0 to refuse)" } else { "" });
    }
    // Any other servers this one hosts.
    hosting::start_all(&state_for_shutdown).await;
    // And its plugins.
    plugins::start_all(state_for_shutdown.clone());

    // Stop cleanly on Ctrl+C or SIGTERM (`systemctl stop/restart`): tell the
    // apps it's a restart (they reconnect on their own, and rejoin calls),
    // flush the database, and exit — without waiting on open connections,
    // which would otherwise hold up a restart.
    let shutdown_state = state_for_shutdown;
    tokio::select! {
        r = tls::serve(listener, app) => { r.unwrap(); }
        _ = shutdown_signal() => {
            tracing::info!("shutting down");
            let _ = shutdown_state.tx.send(serde_json::json!({ "type": "server_restarting" }).to_string());
            tokio::time::sleep(std::time::Duration::from_millis(300)).await; // let that notice go out
            shutdown_state.hosting.stop_all().await; // servers this one hosts stop with it
            shutdown_state.plugins.stop_all().await;  // and its plugins
            shutdown_state.pool.close().await;
        }
    }
}

/// Running `owner-key` as root inside the service's data directory would
/// leave root-owned database files behind that the service then can't
/// write to. Point people at the right way instead.
fn refuse_root_in_service_dir() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let am_root = std::fs::read_to_string("/proc/self/status").ok()
            .and_then(|st| st.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().nth(1) == Some("0")))
            .unwrap_or(false);
        let dir_owner = std::fs::metadata(".").map(|m| m.uid()).unwrap_or(0);
        if am_root && dir_owner != 0 {
            let dir = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
            eprintln!("This data directory belongs to the service's user — run it as that user so file ownership stays right:");
            eprintln!("    sudo -u chriscord chriscord-server --data-dir {dir} {}", std::env::args().last().unwrap_or_default());
            std::process::exit(1);
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async { let _ = tokio::signal::ctrl_c().await; };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => { s.recv().await; }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}
