// voice.rs — WebRTC SFU logic for voice channels.
//
// This file has been built and run successfully multiple times over the
// course of development, with mute, deafen, and real two-way audio
// between separate machines all confirmed working — it's no longer a
// first draft. Worth knowing about the UDP networking setup specifically:
// all voice traffic now runs over ONE muxed UDP port (ice_udp_port, the
// same number as the HTTP/WebSocket port, so the router only needs 7070
// forwarded as TCP+UDP). See ice_udp_port's own comment for why earlier
// single-port attempts failed and what makes this one work.
//
// Design — each participant's offer declares its own real shape upfront:
// their own mic (transceiver 0) plus one receive-only placeholder per
// other participant they already know about at join time (transceivers
// 1..), sent alongside the offer as an ordered `expected_others` list. The
// server attaches each known participant's audio to its matching
// placeholder by position — never adding media sections the offer didn't
// already reserve, since an SDP answer can't validly declare more
// sections than its offer did.
//   - RTP forwarding: each participant's OWN incoming audio, once
//     negotiated, gets read from their PeerConnection and written into a
//     single shared TrackLocalStaticRTP unique to them. That same shared
//     track object gets attached to every OTHER participant's matching
//     placeholder transceiver. Writing to it once fans out to everyone
//     who has it attached — the standard SFU forwarding pattern, and
//     what keeps the server from ever needing to decode or re-encode
//     audio: it only ever moves RTP packets around.
//   - Seamless mid-call updates: when someone joins AFTER others are
//     already connected, those existing participants' connections are
//     never torn down or rebuilt. Instead the server renegotiates each of
//     them in place — adds a new transceiver to their already-established
//     PeerConnection, attaches the new participant's source to it, and
//     sends them a fresh offer for just that one connection (see
//     renegotiate_one/renegotiate_others_for_new_source below). Their own
//     already-flowing audio, ICE state, and everyone else they can
//     already hear are completely unaffected — this is what replaced the
//     earlier "everyone re-offers from scratch on every roster change"
//     design, which caused a brief audible drop for every other
//     participant whenever anyone joined or left. Leaving still doesn't
//     trigger a renegotiation to remove that participant's section — their
//     track just stops producing audio, which is harmless and keeps this
//     simpler; only joining requires proactively updating everyone else.
//
// Video (webcams) rides the same connections. A client's offer may carry
// one extra send-only video section, AFTER all the audio placeholders (so
// the by-position audio mapping above is untouched). Its packets only
// start once that person turns their camera on — that's when on_track
// fires for it, and the server makes a per-person video source just like
// the audio one and renegotiates everyone else's connection to add it
// (renegotiate_one handles audio and video together). Someone who joins
// later gets everyone's existing video added by a renegotiation shortly
// after their own answer. Turning a camera off just stops the packets;
// whether a camera is on is signalled separately (voice_video in ws.rs),
// which is what the apps go by. Video is only ever forwarded, never
// decoded — a viewer whose picture needs a fresh start asks for a
// keyframe (voice_keyframe), which reaches the sender as an RTCP PLI.
//
// Screens can come in two versions. A viewer may ask to watch at no more
// than some size and frame rate (voice_watch's height/fps — the app's
// "Override stream native settings"). When anyone watching a screen wants
// less than it's shared at, the sharer is asked (voice_screen_low) to send
// a second, smaller version on its "screenlow" section, at the largest size
// and frame rate any of them asked for; those viewers are sent that one,
// everyone else the full one. When nobody wants it any more, the sharer is
// told to stop it. Moving a viewer between the two gives them a new
// section (see forget_screen_slots for why a section can't switch).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::Mutex as AsyncMutex;

use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::{APIBuilder, API};
use webrtc::ice::network_type::NetworkType;
use webrtc::ice::udp_mux::{UDPMuxDefault, UDPMuxParams};
use webrtc::ice::udp_network::UDPNetwork;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::signaling_state::RTCSignalingState;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpHeaderExtensionCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver;
use webrtc::rtp_transceiver::RTCRtpTransceiver;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::sdp::extmap::SDES_MID_URI;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};
use webrtc::track::track_remote::TrackRemote;

use crate::state::AppState;

/// (board_id, username) — a participant's identity within one voice board.
type ParticipantKey = (String, String);

// ── Voice moderation: what the server won't pass on ──────────────────────────
//
// Enforced here, in the forwarding itself, so it holds whatever someone's
// app does: a blocked microphone's packets are simply dropped (no Speak
// permission, or server-muted), as are a camera's and a screen share's (no
// Video permission). A server-deafened person's connection has every voice
// section paused, so no one's voice reaches them. ws.rs decides who's
// blocked (update_voice_blocks) and who's deafened.

/// Their microphone isn't forwarded.
pub const BLOCK_AUDIO: u8 = 1;
/// Their camera and screen share (and its sound) aren't forwarded.
pub const BLOCK_VIDEO: u8 = 2;

fn blocks() -> &'static std::sync::RwLock<HashMap<String, u8>> {
    static B: std::sync::OnceLock<std::sync::RwLock<HashMap<String, u8>>> = std::sync::OnceLock::new();
    B.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

pub fn set_blocked(username: &str, bits: u8) {
    let mut b = blocks().write().unwrap();
    if bits == 0 { b.remove(username); } else { b.insert(username.to_string(), bits); }
}

/// What isn't forwarded from this person (BLOCK_* bits). Checked for every
/// packet, so it's a plain read lock and a lookup.
pub fn blocked(username: &str) -> u8 {
    blocks().read().unwrap().get(username).copied().unwrap_or(0)
}

fn deafened_set() -> &'static std::sync::Mutex<HashSet<String>> {
    static D: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    D.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

pub fn is_server_deafened(username: &str) -> bool {
    deafened_set().lock().unwrap().contains(username)
}

/// People whose roles don't allow Listen: sent no one's voice, the same way
/// as server-deafened, but kept apart so lifting a server deafen doesn't
/// let them hear (and gaining Listen doesn't lift a deafen).
fn no_listen_set() -> &'static std::sync::Mutex<HashSet<String>> {
    static N: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    N.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

pub fn cannot_listen(username: &str) -> bool {
    no_listen_set().lock().unwrap().contains(username)
}

/// Whether voices are held back from them, for either reason.
fn hears_nobody(username: &str) -> bool {
    is_server_deafened(username) || cannot_listen(username)
}

/// Sets whether someone may hear others (their Listen permission), and
/// applies it to the call they're in. Returns whether it changed.
pub async fn set_can_listen(state: &Arc<AppState>, username: &str, can: bool) -> bool {
    let changed = {
        let mut n = no_listen_set().lock().unwrap();
        if can { n.remove(username) } else { n.insert(username.to_string()) }
    };
    if changed {
        let board = { state.voice.lock().unwrap().get(username).cloned() };
        if let Some(board) = board {
            apply_deafen(state, &(board, username.to_string())).await;
        }
        watch_deafen(state, username);
    }
    changed
}

/// Marks someone server-deafened without anything else — for loading the
/// saved ones when the server starts (ws::init_moderation).
pub fn mark_server_deafened(username: &str) {
    deafened_set().lock().unwrap().insert(username.to_string());
}

fn deafen_watched() -> &'static std::sync::Mutex<HashSet<String>> {
    static W: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    W.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// Keeps someone who hears no one (server-deafened, or no Listen) that way
/// for as long as they're in a call: every couple of seconds, any voice
/// that's reached their connection since (someone joined, a renegotiation,
/// their own rejoin) is paused too. Pausing what's already paused is
/// nothing, so this is cheap. Stops when it's lifted or they leave the call
/// (joining again starts it again: handle_offer).
pub fn watch_deafen(state: &Arc<AppState>, username: &str) {
    if !hears_nobody(username) { return; }
    if !deafen_watched().lock().unwrap().insert(username.to_string()) { return; } // already watching
    let state = Arc::clone(state);
    let username = username.to_string();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !hears_nobody(&username) { break; }
            let board = { state.voice.lock().unwrap().get(&username).cloned() };
            let Some(board) = board else { break };
            apply_deafen(&state, &(board, username.clone())).await;
        }
        deafen_watched().lock().unwrap().remove(&username);
    });
}

/// Everyone server-deafened right now (for voice_state).
pub fn server_deafened() -> Vec<String> {
    deafened_set().lock().unwrap().iter().cloned().collect()
}

/// The voice sections paused on each deafened person's connection, and
/// whose voice each carried, so they can be resumed.
type PausedVoices = HashMap<ParticipantKey, Vec<(Arc<RTCRtpTransceiver>, String)>>;
fn paused_voices() -> &'static std::sync::Mutex<PausedVoices> {
    static P: std::sync::OnceLock<std::sync::Mutex<PausedVoices>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Server-deafens (or undeafens) someone, in whatever call they're in now
/// and any they join while it lasts.
pub async fn set_server_deafened(state: &Arc<AppState>, username: &str, on: bool) {
    {
        let mut d = deafened_set().lock().unwrap();
        if on { d.insert(username.to_string()); } else { d.remove(username); }
    }
    let board = { state.voice.lock().unwrap().get(username).cloned() };
    if let Some(board) = board {
        apply_deafen(state, &(board, username.to_string())).await;
    }
    watch_deafen(state, username);
}

/// Pauses every voice sent on a deafened person's connection, or resumes
/// them when they're not. (Pausing and resuming the same source is what
/// replace_track does reliably here — see forget_screen_slots.)
async fn apply_deafen(state: &Arc<AppState>, key: &ParticipantKey) {
    if hears_nobody(&key.1) {
        let pc = { state.voice_runtime.connections.lock().await.get(key).cloned() };
        let Some(pc) = pc else { return };
        let mut paused: Vec<(Arc<RTCRtpTransceiver>, String)> = Vec::new();
        for transceiver in pc.get_transceivers().await {
            let sender = transceiver.sender().await;
            let Some(track) = sender.track().await else { continue }; // empty, or paused already
            // Voices are the "audio-<username>" sources (a screen share's
            // sound is "screenaudio-…": watched streams keep their sound,
            // like the app's own deafen).
            let Some(other) = track.id().strip_prefix("audio-").map(str::to_string) else { continue };
            if sender.replace_track(None).await.is_ok() {
                paused.push((transceiver, other));
            }
        }
        if !paused.is_empty() {
            tracing::info!("voice: {} hears no one (server-deafened or no Listen) — {} voice(s) paused", key.1, paused.len());
            paused_voices().lock().unwrap().entry(key.clone()).or_default().extend(paused);
        }
    } else {
        let paused = paused_voices().lock().unwrap().remove(key).unwrap_or_default();
        if paused.is_empty() { return; }
        let tracks: Vec<Option<Arc<TrackLocalStaticRTP>>> = {
            let sources = state.voice_runtime.sources.lock().await;
            paused.iter().map(|(_, other)| sources.get(&(key.0.clone(), other.clone())).cloned()).collect()
        };
        for ((transceiver, _), track) in paused.into_iter().zip(tracks) {
            let Some(track) = track else { continue }; // they've left
            let sender = transceiver.sender().await;
            let track_dyn: Arc<dyn TrackLocal + Send + Sync> = track as _;
            let _ = sender.replace_track(Some(track_dyn)).await;
        }
        tracing::info!("voice: {} can hear again", key.1);
    }
}

/// apply_deafen a moment from now — for a connection that's just been
/// (re)negotiated, once its new voice sections are in use.
fn reapply_deafen_soon(state: &Arc<AppState>, key: &ParticipantKey) {
    if !hears_nobody(&key.1) { return; }
    let state = Arc::clone(state);
    let key = key.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        apply_deafen(&state, &key).await;
        watch_deafen(&state, &key.1); // and anything that arrives later
    });
}

/// The single UDP port all voice connections share (muxed by ICE ufrag,
/// then by remote address). Deliberately the same number as the TCP
/// HTTP/WebSocket port so the router only needs 7070 forwarded as TCP+UDP.
///
/// Why the earlier single-port attempts failed (roughness the first time,
/// no audio at all the second, with "Discarded message, not a valid remote
/// candidate" in the log): in webrtc-ice 0.11, gather_candidates_local_
/// udp_mux creates one host candidate per local IP that passes the
/// filters, all sharing the muxed socket, and start_candidate spawns a
/// separate recv_loop per candidate on that same socket. Those loops race
/// for every packet, and each validates a packet against its OWN
/// candidate's network type — so e.g. an IPv6 candidate's loop reading a
/// packet from an IPv4 client drops it. The interface filter didn't help
/// because it filters interfaces, not address families: the real
/// interface still contributed its IPv6 addresses.
///
/// The fix is to guarantee exactly ONE host candidate per connection:
/// IPv4-only gathering (set_network_types) plus, optionally, pinning one
/// exact IP (CHRISCORD_ICE_IP via set_ip_filter). With one candidate there
/// is one reader, and nothing to misroute.
///
/// Loopback is always excluded too: 127.0.0.1 is IPv4, so Udp4-only
/// doesn't stop it, and it's a second candidate (second reader) on the
/// same socket that no client can ever reach anyway.
///
/// Reaching the server from outside the LAN: muxed mode skips STUN
/// (server-reflexive) gathering entirely, and in webrtc-ice 0.11 that
/// includes the nat_1to1 "srflx" mapping (agent_gather.rs), so the only
/// built-in option is nat_1to1 "host", which REPLACES the LAN address with
/// the public one — LAN clients then depend on router NAT loopback. So
/// instead, when CHRISCORD_PUBLIC_IP is set, every private-address host
/// candidate is sent to the client twice: once as-is (LAN clients use it)
/// and once with the public IP swapped in (see public_candidate_copy).
/// Checks a remote client sends to publicIP:7070 are port-forwarded to
/// this socket, routed to the right connection by ICE ufrag, and answered
/// from the same socket — so the router's port-forward mapping carries
/// the replies back out. Without CHRISCORD_PUBLIC_IP, only LAN clients can
/// connect: a remote client is only ever told the private LAN address.
/// It's the server's own port: 7070 unless --port (or CHRISCORD_PORT) says
/// otherwise, which is how several servers share one machine (hosting.rs).
fn ice_udp_port() -> u16 { crate::utils::port() }

/// The server's public IPv4 address, from CHRISCORD_PUBLIC_IP (read once).
fn public_ip() -> Option<&'static str> {
    static PUBLIC_IP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PUBLIC_IP
        .get_or_init(|| {
            std::env::var("CHRISCORD_PUBLIC_IP").ok()
                .map(|v| v.trim().to_string())
                .filter(|v| v.parse::<std::net::Ipv4Addr>().is_ok())
        })
        .as_deref()
}

/// Given one of this server's ICE candidate lines, returns a copy
/// advertising `public_ip` in place of a private (RFC 1918) host address —
/// same port, a distinct foundation, and a slightly lower priority so a
/// client that can reach the LAN address still prefers it. Anything that
/// isn't a private IPv4 host candidate is left alone (None).
fn public_candidate_copy(candidate: &str, public_ip: &str) -> Option<String> {
    let mut parts: Vec<String> = candidate.split_whitespace().map(str::to_string).collect();
    // candidate:<foundation> <component> <transport> <priority> <address> <port> typ <type> ...
    if parts.len() < 8 || parts[6] != "typ" || parts[7] != "host" {
        return None;
    }
    let addr: std::net::Ipv4Addr = parts[4].parse().ok()?;
    if !addr.is_private() || parts[4] == public_ip {
        return None;
    }
    let priority: u32 = parts[3].parse().ok()?;
    parts[0] = format!("{}p", parts[0]);
    parts[3] = priority.saturating_sub(1).to_string();
    parts[4] = public_ip.to_string();
    Some(parts.join(" "))
}

/// One screen's send-only section on a viewer's connection.
struct ScreenSlot {
    transceiver: Arc<RTCRtpTransceiver>,
    /// The stream this section was made for — the only one it can play.
    source: Arc<TrackLocalStaticRTP>,
    playing: Option<Arc<TrackLocalStaticRTP>>,
}

/// A size and frame rate: a viewer's limit, a share's own, or what the
/// smaller version is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScreenSize {
    pub height: u32,
    pub fps: u32,
}

pub struct VoiceRuntime {
    api: API,
    /// Each participant's live PeerConnection to the server.
    connections: AsyncMutex<HashMap<ParticipantKey, Arc<RTCPeerConnection>>>,
    /// Each participant's own forwarded audio — written to by their
    /// on_track handler, added as an outgoing track to everyone else's
    /// connection so a single write fans out to the whole room.
    sources: AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    /// For each participant's connection, the set of other usernames it
    /// already has a transceiver attached for — whether from their own
    /// initial offer's expected_others, or from a later seamless
    /// renegotiation when someone new joined after them. This is what lets
    /// renegotiation add only what's actually missing, and lets it safely
    /// run more than once for the same participant without duplicating
    /// attachments.
    attached_peers: AsyncMutex<HashMap<ParticipantKey, HashSet<String>>>,
    /// Each participant's forwarded webcam video, made the first time their
    /// camera's packets arrive (see the design note at the top).
    video_sources: AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    /// The SSRC of each participant's incoming camera stream on their
    /// current connection — where a keyframe request (PLI) has to point.
    video_ssrc: AsyncMutex<HashMap<ParticipantKey, u32>>,
    /// Like attached_peers, for video: whose camera each connection
    /// already has a send-only video section for.
    video_attached: AsyncMutex<HashMap<ParticipantKey, HashSet<String>>>,
    /// Each participant's forwarded screen share — a second video stream,
    /// separate from their camera, made the first time its packets arrive.
    screen_sources: AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    /// The SSRC of each participant's incoming screen stream (keyframe requests).
    screen_ssrc: AsyncMutex<HashMap<ParticipantKey, u32>>,
    /// Whose screens each participant has chosen to watch. Screens are click
    /// to watch: nothing is forwarded to someone until they ask for it.
    screen_watch: AsyncMutex<HashMap<ParticipantKey, HashSet<String>>>,
    /// The send-only video sections each connection already has for screens,
    /// by sharer, and what's playing in each right now (None = paused,
    /// because they stopped watching). Watching again just puts the stream
    /// back in its section — no renegotiation.
    screen_senders: AsyncMutex<HashMap<ParticipantKey, HashMap<String, ScreenSlot>>>,
    /// Like keyframe_last, for screens.
    screen_keyframe_last: AsyncMutex<HashMap<ParticipantKey, Instant>>,
    /// Each sharer's smaller version of their screen (their "screenlow"
    /// section), while someone watching wants one — see the design note.
    screen_low_sources: AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    screen_low_ssrc: AsyncMutex<HashMap<ParticipantKey, u32>>,
    /// The most each viewer wants to receive (absent: screens as shared).
    screen_view: AsyncMutex<HashMap<ParticipantKey, ScreenSize>>,
    /// What each sharer is sharing at (voice_screen_native).
    screen_native: AsyncMutex<HashMap<ParticipantKey, ScreenSize>>,
    /// The smaller version each sharer was last asked for.
    screen_low_asked: AsyncMutex<HashMap<ParticipantKey, ScreenSize>>,
    /// A screen share's sound (the app's "screenaudio" track), forwarded
    /// alongside the picture to the same people — those watching.
    screen_audio_sources: AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    /// Like screen_senders, for that sound's send-only audio sections.
    screen_audio_senders: AsyncMutex<HashMap<ParticipantKey, HashMap<String, ScreenSlot>>>,
    /// One renegotiation at a time per connection — a connection has to be
    /// back to "stable" (its last offer answered) before the next offer.
    reneg_locks: AsyncMutex<HashMap<ParticipantKey, Arc<AsyncMutex<()>>>>,
    /// Connections that took too long over an offer and so missed being
    /// told of someone: caught up when their answer does come.
    reneg_missed: AsyncMutex<HashSet<ParticipantKey>>,
    /// When each camera was last asked for a keyframe, so a burst of
    /// requests (several viewers at once) becomes one.
    keyframe_last: AsyncMutex<HashMap<ParticipantKey, Instant>>,
}

impl VoiceRuntime {
    pub async fn new() -> Self {
        let mut media_engine = MediaEngine::default();
        media_engine
            .register_default_codecs()
            .expect("register default codecs");
        // Every offer here has multiple audio m= sections bundled together
        // (this participant's own mic, plus one receive-only placeholder
        // per other participant — see handle_offer's own comment on
        // expected_others). Without this, the server has no negotiated way
        // to tell incoming packets on different sections apart, and falls
        // back to a probing path that only works reliably when every
        // packet's `mid` RTP header extension gets through — occasionally
        // it doesn't, and that participant's audio silently stops for the
        // rest of that connection ("Incoming unhandled RTP ssrc(...), on_
        // track will not be fired. mid RTP Extensions required for
        // Simulcast" in the server log). Registering it here is what makes
        // the server actually negotiate and use it. Confirmed against this
        // project's exact pinned v0.11 source, where this identical
        // register_header_extension pattern is already used elsewhere
        // (interceptor_registry, for a different extension) — not just a
        // method signature, but code known to compile and run in this
        // exact version.
        media_engine
            .register_header_extension(
                RTCRtpHeaderExtensionCapability { uri: SDES_MID_URI.to_owned() },
                RTPCodecType::Audio,
                None,
            )
            .expect("register mid header extension for audio");
        // Same for video, which shares the bundle once cameras are on.
        media_engine
            .register_header_extension(
                RTCRtpHeaderExtensionCapability { uri: SDES_MID_URI.to_owned() },
                RTPCodecType::Video,
                None,
            )
            .expect("register mid header extension for video");
        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut media_engine)
            .expect("register default interceptors");
        let socket = UdpSocket::bind(("0.0.0.0", ice_udp_port()))
            .await
            .expect("failed to bind voice UDP port — is something else already using it?");
        tracing::info!("voice: all voice traffic muxed over UDP port {}", ice_udp_port());
        let udp_mux = UDPMuxDefault::new(UDPMuxParams::new(socket));
        let mut setting_engine = SettingEngine::default();
        // How far behind the newest a packet may come and still be taken
        // (a copy of one that's been is refused either way). It's 64 unless
        // set: less than a tenth of a second of a shared screen, so a lost
        // packet sent again came too late to count.
        setting_engine.set_srtp_replay_protection_window(4096);
        setting_engine.set_udp_network(UDPNetwork::Muxed(udp_mux));
        // IPv4 only — this is what stops IPv6 addresses on the real
        // interface from adding extra candidates (and extra readers) on the
        // shared socket. See ice_udp_port's comment.
        setting_engine.set_network_types(vec![NetworkType::Udp4]);
        // Never gather loopback (see ice_udp_port). Optionally pin the
        // single exact IP to gather from, e.g. CHRISCORD_ICE_IP=192.168.1.50
        // — useful if the chosen interface has more than one IPv4 address.
        let wanted: Option<std::net::IpAddr> = std::env::var("CHRISCORD_ICE_IP").ok().map(|ip| {
            ip.trim().parse().expect("CHRISCORD_ICE_IP must be a valid IP address")
        });
        if let Some(w) = wanted {
            tracing::info!("voice: CHRISCORD_ICE_IP set — only gathering from {w}");
        }
        setting_engine.set_ip_filter(Box::new(move |addr: std::net::IpAddr| {
            !addr.is_loopback() && wanted.map_or(true, |w| addr == w)
        }));
        // Clients outside the LAN get the public IP as an extra candidate
        // (see ice_udp_port). e.g. CHRISCORD_PUBLIC_IP=203.0.113.7
        match (public_ip(), std::env::var("CHRISCORD_PUBLIC_IP")) {
            (Some(ip), _) => tracing::info!(
                "voice: CHRISCORD_PUBLIC_IP={ip} — advertising it alongside the LAN address (forward UDP {} to this machine)", ice_udp_port()
            ),
            (None, Ok(bad)) if !bad.trim().is_empty() => tracing::warn!(
                "voice: CHRISCORD_PUBLIC_IP={bad:?} is not an IPv4 address — ignoring it; only LAN clients can connect to voice"
            ),
            _ => tracing::warn!(
                "voice: CHRISCORD_PUBLIC_IP not set — only LAN clients can connect to voice"
            ),
        }
        // Filters which network interfaces ICE gathers candidates from —
        // confirmed true=keep/false=exclude against pion's own
        // documentation for this identical API (this Rust crate is an
        // explicit port of it). Logged at info level (the default visible
        // level, no RUST_LOG needed) so it's easy to confirm which
        // interfaces actually got included or excluded on a given machine.
        // The interface(s) ICE should actually gather candidates from can
        // be set explicitly via CHRISCORD_ICE_INTERFACES — a comma-
        // separated list of exact interface names, e.g. "eth0" or
        // "eth0,wlan0". This takes priority whenever set, and is the
        // precise, no-guessing alternative to the exclusion heuristic
        // below: find the right value with `ip route get 8.8.8.8` (the
        // name shown after "dev" is the interface actually used to reach
        // the internet) or `ip addr` (match against whichever IP is
        // already known to be the real one). Without it set, this falls
        // back to excluding common virtual/VPN/container interface name
        // patterns — a reasonable default, but a guess at naming
        // conventions rather than a confirmed fit for any specific
        // machine, since this project has no way to know a given server
        // host's actual interface list ahead of time.
        let explicit_interfaces: Vec<String> = std::env::var("CHRISCORD_ICE_INTERFACES")
            .ok()
            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        if explicit_interfaces.is_empty() {
            tracing::info!(
                "voice: CHRISCORD_ICE_INTERFACES not set — falling back to excluding common virtual/VPN/container interface name patterns"
            );
        } else {
            tracing::info!("voice: CHRISCORD_ICE_INTERFACES set — only gathering candidates from: {explicit_interfaces:?}");
        }
        setting_engine.set_interface_filter(Box::new(move |interface_name: &str| {
            let keep = if explicit_interfaces.is_empty() {
                let excluded_prefixes = [
                    "docker", "veth", "br-", "tun", "tap", "wg", "vbox", "vmnet", "virbr",
                ];
                !excluded_prefixes.iter().any(|p| interface_name.starts_with(p))
            } else {
                explicit_interfaces.iter().any(|i| i == interface_name)
            };
            tracing::info!(
                "voice: ICE interface {interface_name}: {}",
                if keep { "included" } else { "excluded" }
            );
            keep
        }));
        let api = APIBuilder::new()
            .with_setting_engine(setting_engine)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build();
        Self {
            api,
            connections: AsyncMutex::new(HashMap::new()),
            sources: AsyncMutex::new(HashMap::new()),
            attached_peers: AsyncMutex::new(HashMap::new()),
            video_sources: AsyncMutex::new(HashMap::new()),
            video_ssrc: AsyncMutex::new(HashMap::new()),
            video_attached: AsyncMutex::new(HashMap::new()),
            reneg_locks: AsyncMutex::new(HashMap::new()),
            reneg_missed: AsyncMutex::new(HashSet::new()),
            keyframe_last: AsyncMutex::new(HashMap::new()),
            screen_sources: AsyncMutex::new(HashMap::new()),
            screen_ssrc: AsyncMutex::new(HashMap::new()),
            screen_watch: AsyncMutex::new(HashMap::new()),
            screen_senders: AsyncMutex::new(HashMap::new()),
            screen_keyframe_last: AsyncMutex::new(HashMap::new()),
            screen_low_sources: AsyncMutex::new(HashMap::new()),
            screen_low_ssrc: AsyncMutex::new(HashMap::new()),
            screen_view: AsyncMutex::new(HashMap::new()),
            screen_native: AsyncMutex::new(HashMap::new()),
            screen_low_asked: AsyncMutex::new(HashMap::new()),
            screen_audio_sources: AsyncMutex::new(HashMap::new()),
            screen_audio_senders: AsyncMutex::new(HashMap::new()),
        }
    }
}

/// Handles an incoming SDP offer for a (board, user) pair: tears down any
/// existing connection for that exact pair, and returns the SDP answer to
/// send back over the signaling WebSocket.
///
/// `expected_others` is the ordered list of usernames the client declared
/// placeholder receive-only transceivers for when it built this offer —
/// transceiver index 0 is always this participant's own mic (from
/// AddTrack on their side), and transceiver index i+1 corresponds to
/// expected_others[i]. This is what makes attaching each other
/// participant's audio valid: an answer can't declare more media sections
/// than the offer did, so the client has to reserve the slots upfront
/// rather than the server trying to invent extra ones. `others` is the
/// server's own, independently-tracked roster — kept only for logging, so
/// a mismatch between what the client expected and what the server
/// actually knows is visible rather than silently papered over.
pub async fn handle_offer(
    state: &Arc<AppState>,
    board_id: &str,
    username: &str,
    offer_sdp: &str,
    others: &[String],
    expected_others: &[String],
) -> Result<String, String> {
    tracing::info!(
        "voice: offer from {username} for board {board_id} — server knows of {:?}, client expected {:?}",
        others, expected_others,
    );
    let key: ParticipantKey = (board_id.to_string(), username.to_string());

    // Someone's in one channel at a time, and moving to another needs no
    // leave_voice: their connection to the old one is closed here. (Left
    // open, it was never answered again, so everyone who joined that channel
    // later waited on it.) Here rather than at join_voice, because by now
    // the app has let go of that connection itself.
    let elsewhere: Vec<String> = {
        let connections = state.voice_runtime.connections.lock().await;
        connections.keys().filter(|(b, u)| u == username && b != board_id).map(|(b, _)| b.clone()).collect()
    };
    for old_board in elsewhere {
        close_participant(state, &old_board, username).await;
    }

    // Tear down any previous connection for this exact participant first —
    // this is what makes a "someone joined/left, please refresh" re-offer
    // work correctly: it's handled identically to a first-time join,
    // nothing about this path needs to know which case it is. Note this
    // only removes the PeerConnection, not the source track below — see
    // its own comment for why that has to persist across a refresh.
    if let Some(old_pc) = state.voice_runtime.connections.lock().await.remove(&key) {
        let _ = old_pc.close().await;
    }
    // A fresh connection starts with nobody's voice or video attached:
    // keeping the old one's list meant someone who joined while this
    // participant was reconnecting counted as attached, and wasn't.
    state.voice_runtime.attached_peers.lock().await.remove(&key);
    state.voice_runtime.reneg_missed.lock().await.remove(&key);
    state.voice_runtime.video_attached.lock().await.remove(&key);
    state.voice_runtime.screen_senders.lock().await.remove(&key);
    state.voice_runtime.screen_audio_senders.lock().await.remove(&key);

    let config = RTCConfiguration {
        // Note: with the muxed UDP port, webrtc-ice 0.11 skips STUN
        // gathering entirely, so these servers are currently unused — the
        // public address comes from CHRISCORD_PUBLIC_IP instead (see
        // ice_udp_port). Kept so switching back to an ephemeral port range
        // wouldn't also need this restored.
        ice_servers: vec![
            RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                ..Default::default()
            },
            RTCIceServer {
                urls: vec!["stun:stun.cloudflare.com:3478".to_owned()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let pc = Arc::new(
        state
            .voice_runtime
            .api
            .new_peer_connection(config)
            .await
            .map_err(|e| format!("failed to create peer connection: {e}"))?,
    );

    // This participant's own outgoing audio, once their microphone track
    // arrives below. Reuses the existing source object for this
    // (board, username) if a previous connection already registered one,
    // rather than creating a fresh one on every refresh: other
    // participants' connections may already have this exact object
    // attached to one of their transceivers, and replacing it out from
    // under them would silently orphan their attachment — their
    // transceiver would keep pointing at a track nobody writes to
    // anymore, with nothing to tell them to reattach to a new one. The
    // source is this participant's stable identity across reconnects;
    // only the PeerConnection writing into it actually needs rebuilding.
    let mut is_new_participant = false;
    let my_source = {
        let mut sources = state.voice_runtime.sources.lock().await;
        match sources.get(&key) {
            Some(existing) => Arc::clone(existing),
            None => {
                is_new_participant = true;
                let fresh = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: "audio/opus".to_owned(),
                        clock_rate: 48000,
                        channels: 1,
                        ..Default::default()
                    },
                    format!("audio-{username}"),
                    format!("chriscord-{username}"),
                ));
                sources.insert(key.clone(), Arc::clone(&fresh));
                fresh
            }
        }
    };

    // When this participant's own microphone track arrives, forward every
    // RTP packet into their shared outgoing source — this is the actual
    // "selective forwarding" step; every other participant's connection
    // that has attached this same track object receives these packets too.
    let forward_target = Arc::clone(&my_source);
    let username_for_track = username.to_string();
    let state_for_track = Arc::clone(state);
    let key_for_track = key.clone();
    pc.on_track(Box::new(
        move |remote: Arc<TrackRemote>, _receiver: Arc<RTCRtpReceiver>, _transceiver: Arc<RTCRtpTransceiver>| {
            let audio_target = Arc::clone(&forward_target);
            let username_for_track = username_for_track.clone();
            let state = Arc::clone(&state_for_track);
            let key = key_for_track.clone();
            Box::pin(async move {
                // Their camera (it only arrives once it's turned on), or their mic.
                // The app names its screen track "screen" (its camera is "video").
                let is_screen_low = remote.kind() == RTPCodecType::Video && remote.id() == "screenlow";
                let is_screen = !is_screen_low
                    && remote.kind() == RTPCodecType::Video
                    && (remote.id() == "screen" || remote.stream_id() == "chriscord-screen");
                let is_screen_audio = remote.kind() == RTPCodecType::Audio && remote.id() == "screenaudio";
                // Which permission this track needs to be passed on: their
                // mic, Speak (and not server-muted); anything else, Video.
                let block_bit = if remote.kind() == RTPCodecType::Audio && !is_screen_audio { BLOCK_AUDIO } else { BLOCK_VIDEO };
                let forward_target = if is_screen_audio {
                    tracing::info!("voice: {username_for_track}'s screen share sound arrived");
                    match screen_audio_source_for(&state, &key, remote.codec().capability).await {
                        Some(t) => t,
                        None => return,
                    }
                } else if is_screen_low {
                    tracing::info!("voice: {username_for_track}'s smaller screen share stream arrived");
                    match screen_low_source_for(&state, &key, remote.ssrc(), remote.codec().capability).await {
                        Some(t) => t,
                        None => return,
                    }
                } else if is_screen {
                    tracing::info!("voice: {username_for_track}'s screen share stream arrived");
                    match screen_source_for(&state, &key, remote.ssrc(), remote.codec().capability).await {
                        Some(t) => t,
                        None => return,
                    }
                } else if remote.kind() == RTPCodecType::Video {
                    tracing::info!("voice: {username_for_track}'s camera stream arrived");
                    match video_source_for(&state, &key, remote.ssrc(), remote.codec().capability).await {
                        Some(t) => t,
                        None => return, // they've already left this call
                    }
                } else {
                    tracing::info!("voice: {username_for_track}'s microphone stream arrived");
                    audio_target
                };
                // The forwarding loop runs on its own task, NOT inside this
                // callback: webrtc-rs holds a lock for as long as an on_track
                // callback runs, so a loop in here (as before) meant the first
                // track — usually the mic — blocked every later one, and a
                // camera's track never arrived at all.
                tokio::spawn(async move {
                    loop {
                        match remote.read_rtp().await {
                            Ok((packet, _attrs)) => {
                                if (blocked(&username_for_track) & block_bit) != 0 {
                                    continue; // not allowed to be heard / seen right now: dropped
                                }
                                if forward_target.write_rtp(&packet).await.is_err() {
                                    break; // no one listening anymore — connection likely closing
                                }
                            }
                            Err(_) => {
                                tracing::debug!("voice: remote track ended for {username_for_track}");
                                break;
                            }
                        }
                    }
                });
            })
        },
    ));

    // Trickle ICE candidates back to this participant as they're
    // gathered, over the same WebSocket they're already connected on.
    // Delivery itself (finding their connection and sending) lives in
    // ws.rs, which owns the actual socket — this just hands candidates
    // off as they're found.
    let state_for_ice = Arc::clone(state);
    let username_for_ice = username.to_string();
    // Each connection's state, so a call that never connects (or drops)
    // shows up in the log with who and when.
    let username_for_state = username.to_string();
    pc.on_peer_connection_state_change(Box::new(move |st| {
        tracing::info!("voice: {username_for_state}'s connection is {st}");
        Box::pin(async {})
    }));
    pc.on_ice_candidate(Box::new(move |candidate: Option<RTCIceCandidate>| {
        let state_for_ice = Arc::clone(&state_for_ice);
        let username_for_ice = username_for_ice.clone();
        Box::pin(async move {
            let candidate = match candidate {
                Some(c) => c,
                None => return, // gathering finished — nothing further to send
            };
            let init = match candidate.to_json() {
                Ok(init) => init,
                Err(e) => {
                    tracing::warn!("voice: failed to serialize ICE candidate: {e}");
                    return;
                }
            };
            // The public-IP twin of a LAN candidate, for clients outside the
            // LAN (see ice_udp_port) — sent right after the original.
            let public_copy = public_ip().and_then(|ip| public_candidate_copy(&init.candidate, ip));
            for candidate in std::iter::once(init.candidate.clone()).chain(public_copy) {
                crate::ws::send_to_user(
                    &state_for_ice,
                    &username_for_ice,
                    serde_json::json!({
                        "type": "voice_ice",
                        "candidate": candidate,
                        "sdp_mid": init.sdp_mid,
                        "sdp_mline_index": init.sdp_mline_index,
                    }),
                );
            }
        })
    }));

    let remote_desc = RTCSessionDescription::offer(offer_sdp.to_string())
        .map_err(|e| format!("invalid offer SDP: {e}"))?;
    pc.set_remote_description(remote_desc)
        .await
        .map_err(|e| format!("set_remote_description failed: {e}"))?;

    // The offer's own transceivers now exist, created from its media
    // sections by set_remote_description above: index 0 is this
    // participant's own mic (already covered by on_track), and indices
    // 1.. are the placeholder receive-only slots the client declared, one
    // per expected_others entry, in the same order. Attach each known
    // participant's already-forwarded audio to its matching placeholder
    // by position — this is what a plain add_track before
    // set_remote_description couldn't validly do, since an answer can't
    // declare more media sections than the offer did. A placeholder with
    // nothing to attach yet (someone who hasn't finished negotiating), or
    // an offer that declared more placeholders than expected_others names
    // (always at least one, even solo, to avoid a known pion/webrtc-rs bug
    // where a single-media-section offer's on_track never fires at all),
    // simply stays empty and unused — harmless.
    let transceivers = pc.get_transceivers().await;
    let mut newly_attached: Vec<String> = Vec::new();
    {
        let sources = state.voice_runtime.sources.lock().await;
        for (i, other) in expected_others.iter().enumerate() {
            let transceiver_index = i + 1; // index 0 is this participant's own mic
            let Some(transceiver) = transceivers.get(transceiver_index) else {
                tracing::warn!(
                    "voice: {username}'s offer didn't declare a placeholder for {other} at index {transceiver_index}"
                );
                continue;
            };
            let other_key = (board_id.to_string(), other.clone());
            let Some(track) = sources.get(&other_key) else {
                continue; // other participant hasn't finished negotiating yet
            };
            let track_dyn: Arc<dyn TrackLocal + Send + Sync> = Arc::clone(track) as _;
            let sender = transceiver.sender().await;
            if let Err(e) = transceiver.set_sender_track(sender, Some(track_dyn)).await {
                tracing::warn!("voice: failed to attach {other}'s audio to {username}'s connection: {e}");
                continue;
            }
            transceiver.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
            newly_attached.push(other.clone());
        }
    }
    if !newly_attached.is_empty() {
        let mut attached = state.voice_runtime.attached_peers.lock().await;
        attached.entry(key.clone()).or_default().extend(newly_attached);
    }

    let answer = pc
        .create_answer(None)
        .await
        .map_err(|e| format!("create_answer failed: {e}"))?;
    pc.set_local_description(answer.clone())
        .await
        .map_err(|e| format!("set_local_description failed: {e}"))?;

    state.voice_runtime.connections.lock().await.insert(key.clone(), Arc::clone(&pc));

    tracing::info!("voice: {username}'s connection is up");

    // Once this answer has landed, add whatever the offer had no place for:
    // cameras already on, screens they were watching before reconnecting,
    // and the voice of anyone who joined at the same moment (whom the app
    // didn't know of when it made its offer). Nothing missing: a no-op.
    {
        let state = Arc::clone(state);
        let key = key.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let pc = state.voice_runtime.connections.lock().await.get(&key).cloned();
            if let Some(pc) = pc {
                if let Err(e) = renegotiate_one(&state, &key, &pc, &key.0).await {
                    tracing::warn!("voice: completing {}'s connection failed: {e}", key.1);
                }
            }
        });
    }

    // A genuinely new participant (not a refresh/reconnect of an existing
    // one) — trigger seamless renegotiation on everyone else's EXISTING
    // connections in the background, so they hear this new participant
    // without their own connection ever being touched. Spawned rather than
    // awaited here so this new participant's own answer isn't held up
    // waiting on however many other renegotiations there are to do.
    if is_new_participant {
        let state_for_renegotiate = Arc::clone(state);
        let board_id_owned = board_id.to_string();
        let username_owned = username.to_string();
        tokio::spawn(async move {
            renegotiate_others_for_new_source(&state_for_renegotiate, &board_id_owned, &username_owned).await;
        });
    }
    // Server-deafened: the voices just attached are paused once it's up.
    reapply_deafen_soon(state, &key);

    Ok(answer.sdp)
}

/// Renegotiates every other current participant's EXISTING connection on
/// this board to add the newly-joined participant's audio —
/// this is the actual "seamless" mechanism: their own established
/// PeerConnection, ICE state, and already-flowing audio to and from them
/// are never touched. All at once: each connection waits only for itself,
/// so someone whose app has crashed or lost its network (and won't answer)
/// doesn't keep everyone after them from hearing the newcomer. Two people
/// joining moments apart still can't both renegotiate the same connection
/// at once — renegotiate_one takes them one at a time per connection.
async fn renegotiate_others_for_new_source(state: &Arc<AppState>, board_id: &str, new_username: &str) {
    let others: Vec<(ParticipantKey, Arc<RTCPeerConnection>)> = {
        let connections = state.voice_runtime.connections.lock().await;
        connections
            .iter()
            .filter(|((b, u), _)| b == board_id && u != new_username)
            .map(|(k, pc)| (k.clone(), Arc::clone(pc)))
            .collect()
    };
    tracing::info!(
        "voice: new audio/video from {new_username} on board {board_id}, renegotiating {} existing connection(s): {:?}",
        others.len(),
        others.iter().map(|(k, _)| &k.1).collect::<Vec<_>>()
    );
    futures_util::future::join_all(others.iter().map(|(key, pc)| async move {
        if let Err(e) = renegotiate_one(state, key, pc, board_id).await {
            tracing::warn!("voice: renegotiation failed for {}: {e}", key.1);
        }
    }))
    .await;
}

/// Adds a transceiver (and attaches its audio) for every current board
/// member this one connection doesn't already have one for — and likewise
/// a video transceiver for every member sharing a camera it doesn't have
/// yet — then renegotiates: create_offer/set_local_description on an
/// ALREADY-established PeerConnection is exactly how WebRTC renegotiation
/// works; nothing about the connection's existing transceivers, ICE state,
/// or already-flowing media is affected by adding more. Checking against
/// attached_peers / video_attached (rather than just adding the one thing
/// that triggered this call) makes this self-healing: if a renegotiation
/// ever gets missed or races with another, the very next one for this
/// same connection picks up anything still missing.
///
/// One at a time per connection (reneg_locks), and only once its last
/// offer has been answered (signaling state back to stable) — WebRTC
/// doesn't allow a new offer while one is still outstanding.
async fn renegotiate_one(
    state: &Arc<AppState>,
    key: &ParticipantKey,
    pc: &Arc<RTCPeerConnection>,
    board_id: &str,
) -> Result<(), String> {
    let username = &key.1;
    let lock = {
        let mut locks = state.voice_runtime.reneg_locks.lock().await;
        Arc::clone(locks.entry(key.clone()).or_default())
    };
    let _one_at_a_time = lock.lock().await;
    for _ in 0..40 {
        match pc.signaling_state() {
            RTCSignalingState::Stable => break,
            RTCSignalingState::Closed => return Ok(()), // they've gone: nobody to tell
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if pc.signaling_state() != RTCSignalingState::Stable {
        // If it's only slow, its answer picks this up (handle_renegotiate_answer).
        state.voice_runtime.reneg_missed.lock().await.insert(key.clone());
        // (Unless that came just now, before this was noted.)
        if pc.signaling_state() != RTCSignalingState::Stable {
            return Err("still waiting on the answer to an earlier renegotiation".to_string());
        }
        state.voice_runtime.reneg_missed.lock().await.remove(key);
    }

    let board_members: Vec<String> = {
        let voice = state.voice.lock().unwrap();
        voice
            .iter()
            .filter(|(u, b)| **b == *board_id && *u != username)
            .map(|(u, _)| u.clone())
            .collect()
        // voice's std::sync::MutexGuard is dropped here, at the end of this
        // block — deliberately, before the .await just below. Holding a
        // std::sync::Mutex guard across an await point isn't valid for a
        // future a tokio::spawn'd task might run (it requires Send, and
        // MutexGuard isn't), unlike the AsyncMutex guards used elsewhere in
        // this file which are fine to hold across an await.
    };
    let missing: Vec<String> = {
        let attached = state.voice_runtime.attached_peers.lock().await;
        let already = attached.get(key).cloned().unwrap_or_default();
        board_members.iter().filter(|u| !already.contains(*u)).cloned().collect()
    };
    let missing_video: Vec<String> = {
        let attached = state.voice_runtime.video_attached.lock().await;
        let already = attached.get(key).cloned().unwrap_or_default();
        let videos = state.voice_runtime.video_sources.lock().await;
        board_members
            .iter()
            .filter(|u| !already.contains(*u) && videos.contains_key(&(board_id.to_string(), (*u).clone())))
            .cloned()
            .collect()
    };
    // Screens (and their sound) they've asked to watch that have no section
    // on this connection yet.
    let rt = &state.voice_runtime;
    let screen_srcs = viewer_screen_sources(rt, key).await;
    let screen_audio_srcs = board_sources(&rt.screen_audio_sources, board_id).await;
    let missing_screen = missing_screen_parts(rt, key, &board_members, &screen_srcs, &rt.screen_senders).await;
    let missing_screen_audio =
        missing_screen_parts(rt, key, &board_members, &screen_audio_srcs, &rt.screen_audio_senders).await;
    if missing.is_empty() && missing_video.is_empty() && missing_screen.is_empty() && missing_screen_audio.is_empty() {
        tracing::info!("voice: renegotiate_one for {username}: nothing missing, no-op");
        return Ok(());
    }
    tracing::info!("voice: renegotiate_one for {username}: missing audio={missing:?} video={missing_video:?} screens={missing_screen:?} screen sound={missing_screen_audio:?}");

    let mut newly_attached = Vec::new();
    {
        let sources = state.voice_runtime.sources.lock().await;
        for other in &missing {
            let other_key = (board_id.to_string(), other.clone());
            let Some(track) = sources.get(&other_key) else {
                tracing::info!("voice: renegotiate_one for {username}: {other}'s source not ready yet, skipping this round");
                continue; // that other participant hasn't finished negotiating yet
            };
            let transceiver = pc
                .add_transceiver_from_kind(
                    RTPCodecType::Audio,
                    Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, send_encodings: vec![] }),
                )
                .await
                .map_err(|e| format!("add_transceiver_from_kind for {other}: {e}"))?;
            let track_dyn: Arc<dyn TrackLocal + Send + Sync> = Arc::clone(track) as _;
            let sender = transceiver.sender().await;
            transceiver
                .set_sender_track(sender, Some(track_dyn))
                .await
                .map_err(|e| format!("set_sender_track for {other}: {e}"))?;
            transceiver.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
            newly_attached.push(other.clone());
        }
    }
    let mut newly_video = Vec::new();
    {
        let videos = state.voice_runtime.video_sources.lock().await;
        for other in &missing_video {
            let Some(track) = videos.get(&(board_id.to_string(), other.clone())) else { continue };
            let transceiver = pc
                .add_transceiver_from_kind(
                    RTPCodecType::Video,
                    Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, send_encodings: vec![] }),
                )
                .await
                .map_err(|e| format!("add video transceiver for {other}: {e}"))?;
            let track_dyn: Arc<dyn TrackLocal + Send + Sync> = Arc::clone(track) as _;
            let sender = transceiver.sender().await;
            transceiver
                .set_sender_track(sender, Some(track_dyn))
                .await
                .map_err(|e| format!("set video sender track for {other}: {e}"))?;
            transceiver.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
            answer_resends(&transceiver).await;
            newly_video.push(other.clone());
        }
    }
    let newly_screen =
        add_screen_sections(pc, key, &missing_screen, RTPCodecType::Video, &screen_srcs, &rt.screen_senders).await?;
    let newly_screen_audio = add_screen_sections(
        pc, key, &missing_screen_audio, RTPCodecType::Audio, &screen_audio_srcs, &rt.screen_audio_senders,
    )
    .await?;
    if newly_attached.is_empty() && newly_video.is_empty() && newly_screen.is_empty() && newly_screen_audio.is_empty() {
        tracing::info!("voice: renegotiate_one for {username}: everyone missing was still mid-negotiation, no-op this round");
        return Ok(()); // everyone missing was still mid-negotiation — nothing to renegotiate yet
    }

    let offer = pc.create_offer(None).await.map_err(|e| format!("create_offer: {e}"))?;
    pc.set_local_description(offer.clone())
        .await
        .map_err(|e| format!("set_local_description: {e}"))?;

    if !newly_attached.is_empty() {
        let mut attached = state.voice_runtime.attached_peers.lock().await;
        attached.entry(key.clone()).or_default().extend(newly_attached.clone());
    }
    if !newly_video.is_empty() {
        let mut attached = state.voice_runtime.video_attached.lock().await;
        attached.entry(key.clone()).or_default().extend(newly_video.clone());
    }

    tracing::info!("voice: renegotiate_one sending offer to {username}, newly attached: audio={newly_attached:?} video={newly_video:?} screens={newly_screen:?} screen sound={newly_screen_audio:?}");
    crate::ws::send_to_user(
        state,
        username,
        serde_json::json!({ "type": "voice_renegotiate", "board_id": board_id, "sdp": offer.sdp }),
    );

    // The new viewer needs a keyframe to start each picture: ask those
    // cameras for one once the renegotiation has had a moment to land.
    if !newly_screen.is_empty() {
        let state_for_kf = Arc::clone(state);
        let board_for_kf = board_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            for other in newly_screen {
                request_screen_keyframe(&state_for_kf, &board_for_kf, &other).await;
            }
        });
    }
    if !newly_video.is_empty() {
        let state_for_kf = Arc::clone(state);
        let board_for_kf = board_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            for other in newly_video {
                request_keyframe(&state_for_kf, &board_for_kf, &other).await;
            }
        });
    }
    // Server-deafened: a voice just added is paused too.
    if !newly_attached.is_empty() {
        reapply_deafen_soon(state, key);
    }
    Ok(())
}

/// The shared outgoing video source for one participant's camera — made
/// the first time it's needed, after which everyone else on the board is
/// renegotiated to receive it. It's in whatever codec their camera arrives
/// in (H.264 normally, VP8 from apps that can't do H.264), so each viewer
/// negotiates exactly that. If someone's codec changes (a different app
/// version rejoined), they get a fresh source and everyone is
/// renegotiated onto it. Also records the camera stream's SSRC on their
/// current connection, for keyframe requests.
async fn video_source_for(
    state: &Arc<AppState>,
    key: &ParticipantKey,
    ssrc: u32,
    codec: RTCRtpCodecCapability,
) -> Option<Arc<TrackLocalStaticRTP>> {
    // A stream from a connection that's already been closed (they left
    // or rejoined) mustn't bring back a camera nobody can see.
    let in_call = { state.voice.lock().unwrap().get(&key.1) == Some(&key.0) };
    if !in_call {
        tracing::info!("voice: ignoring a camera stream from {} — no longer in that call", key.1);
        return None;
    }
    state.voice_runtime.video_ssrc.lock().await.insert(key.clone(), ssrc);
    let (source, fresh) = {
        let mut videos = state.voice_runtime.video_sources.lock().await;
        match videos.get(key) {
            Some(existing) if existing.codec().mime_type.eq_ignore_ascii_case(&codec.mime_type) => {
                (Arc::clone(existing), false)
            }
            _ => {
                let username = &key.1;
                tracing::info!("voice: {username}'s camera is {} ({})", codec.mime_type, codec.sdp_fmtp_line);
                let fresh = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: codec.mime_type.clone(),
                        clock_rate: codec.clock_rate,
                        channels: codec.channels,
                        sdp_fmtp_line: codec.sdp_fmtp_line.clone(),
                        rtcp_feedback: vec![],
                    },
                    format!("video-{username}"),
                    format!("chriscord-{username}"),
                ));
                videos.insert(key.clone(), Arc::clone(&fresh));
                (fresh, true)
            }
        }
    };
    if fresh {
        // Nobody has THIS source yet (a codec change replaces an old one).
        let mut attached = state.voice_runtime.video_attached.lock().await;
        for set in attached.values_mut() {
            set.remove(&key.1);
        }
    }
    if fresh {
        let state = Arc::clone(state);
        let (board_id, username) = key.clone();
        tokio::spawn(async move {
            renegotiate_others_for_new_source(&state, &board_id, &username).await;
        });
    }
    Some(source)
}

/// The shared outgoing source for one participant's screen share, made the
/// first time its packets arrive (kept across reconnects, like the camera's,
/// so viewers' sections stay valid). Viewers only get it once they've
/// clicked to watch (set_watch).
async fn screen_source_for(
    state: &Arc<AppState>,
    key: &ParticipantKey,
    ssrc: u32,
    codec: RTCRtpCodecCapability,
) -> Option<Arc<TrackLocalStaticRTP>> {
    let in_call = { state.voice.lock().unwrap().get(&key.1) == Some(&key.0) };
    if !in_call {
        tracing::info!("voice: ignoring a screen stream from {} — no longer in that call", key.1);
        return None;
    }
    state.voice_runtime.screen_ssrc.lock().await.insert(key.clone(), ssrc);
    let (source, fresh) = {
        let mut screens = state.voice_runtime.screen_sources.lock().await;
        match screens.get(key) {
            Some(existing) if existing.codec().mime_type.eq_ignore_ascii_case(&codec.mime_type) => {
                (Arc::clone(existing), false)
            }
            _ => {
                let username = &key.1;
                tracing::info!("voice: {username}'s screen is {} ({})", codec.mime_type, codec.sdp_fmtp_line);
                let fresh = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: codec.mime_type.clone(),
                        clock_rate: codec.clock_rate,
                        channels: codec.channels,
                        sdp_fmtp_line: codec.sdp_fmtp_line.clone(),
                        rtcp_feedback: vec![],
                    },
                    format!("screen-{username}"),
                    format!("chriscord-{username}"),
                ));
                screens.insert(key.clone(), Arc::clone(&fresh));
                (fresh, true)
            }
        }
    };
    if fresh {
        // Anyone already watching (e.g. they reconnected mid-share) gets it,
        // in new sections (see forget_screen_slots).
        forget_screen_slots(state, key, true, false).await;
        let state = Arc::clone(state);
        let (board_id, sharer) = key.clone();
        tokio::spawn(async move {
            for viewer in screen_watchers(&state, &board_id, &sharer).await {
                apply_screens(&state, &(board_id.clone(), viewer)).await;
            }
        });
    }
    Some(source)
}

/// A sharer's screen (and its sound) is going away or being replaced by a
/// new stream: stop it on every viewer's connection and forget those
/// sections, so the next time someone watches, a fresh section is added by
/// renegotiation. (Switching an existing section over to a *different*
/// source with replace_track sends nothing with this version of webrtc-rs —
/// only pausing and resuming the same source works — so a new stream
/// always gets new sections, like cameras do.)
async fn forget_screen_slots(state: &Arc<AppState>, sharer: &ParticipantKey, video: bool, audio: bool) {
    let rt = &state.voice_runtime;
    let maps = [(video, &rt.screen_senders), (audio, &rt.screen_audio_senders)];
    for (_, senders_map) in maps.into_iter().filter(|(on, _)| *on) {
        let gone: Vec<ScreenSlot> = {
            let mut all = senders_map.lock().await;
            all.iter_mut()
                .filter(|((b, _), _)| *b == sharer.0)
                .filter_map(|(_, slots)| slots.remove(&sharer.1))
                .collect()
        };
        for slot in gone {
            if slot.playing.is_some() {
                let sender = slot.transceiver.sender().await;
                let _ = sender.replace_track(None).await;
            }
        }
    }
}

/// Who on this board is watching this person's screen.
async fn screen_watchers(state: &Arc<AppState>, board_id: &str, sharer: &str) -> Vec<String> {
    let watch = state.voice_runtime.screen_watch.lock().await;
    watch
        .iter()
        .filter(|((b, _), set)| b == board_id && set.contains(sharer))
        .map(|((_, u), _)| u.clone())
        .collect()
}

/// Tells a sharer who's watching their screen (voice_screen_viewers) — sent
/// whenever that changes, so their app can show the count and the names.
pub async fn notify_screen_viewers(state: &Arc<AppState>, board_id: &str, sharer: &str) {
    let mut viewers = screen_watchers(state, board_id, sharer).await;
    viewers.sort();
    crate::ws::send_to_user(
        state,
        sharer,
        serde_json::json!({ "type": "voice_screen_viewers", "board_id": board_id, "viewers": viewers }),
    );
}

/// Click to watch: start (or stop) forwarding someone's screen to a viewer.
/// `limit` is the most they want to receive (None: as shared) — it applies
/// to every screen they watch, so it's updated on each of these.
pub async fn set_watch(
    state: &Arc<AppState>,
    board_id: &str,
    viewer: &str,
    sharer: &str,
    watch: bool,
    limit: Option<ScreenSize>,
) {
    if viewer == sharer {
        return;
    }
    let key: ParticipantKey = (board_id.to_string(), viewer.to_string());
    let rt = &state.voice_runtime;
    let limit_changed = {
        let mut views = rt.screen_view.lock().await;
        let before = views.get(&key).copied();
        match limit {
            Some(l) => views.insert(key.clone(), l),
            None => views.remove(&key),
        };
        before != limit
    };
    let watching: Vec<String> = {
        let mut w = rt.screen_watch.lock().await;
        let set = w.entry(key.clone()).or_default();
        if watch {
            set.insert(sharer.to_string());
        } else {
            set.remove(sharer);
        }
        set.iter().cloned().collect()
    };
    tracing::info!(
        "voice: {viewer} {} watching {sharer}'s screen (at most: {limit:?})",
        if watch { "started" } else { "stopped" }
    );
    // Who might now need a smaller version made (or no longer needs one):
    // this sharer, and — if the viewer's limit changed — everyone they watch.
    let mut sharers = vec![sharer.to_string()];
    if limit_changed {
        sharers.extend(watching.into_iter().filter(|s| s != sharer));
    }
    for s in &sharers {
        update_low_demand(state, board_id, s).await;
    }
    apply_screens(state, &key).await;
    notify_screen_viewers(state, board_id, sharer).await;
}

/// A sharer says what they're sharing at (voice_screen_native).
pub async fn set_screen_native(state: &Arc<AppState>, board_id: &str, sharer: &str, native: ScreenSize) {
    let key: ParticipantKey = (board_id.to_string(), sharer.to_string());
    state.voice_runtime.screen_native.lock().await.insert(key, native);
    update_low_demand(state, board_id, sharer).await;
    for viewer in screen_watchers(state, board_id, sharer).await {
        apply_screens(state, &(board_id.to_string(), viewer)).await;
    }
}

/// Whether a viewer with this limit wants less than a share gives.
fn wants_smaller(limit: Option<ScreenSize>, native: Option<ScreenSize>) -> bool {
    match (limit, native) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(l), Some(n)) => l.height < n.height || l.fps < n.fps,
    }
}

/// Works out whether this sharer should be sending a smaller version, and
/// at what size — the largest any viewer wanting one asked for, never more
/// than the share itself — and tells them if that's changed. When none is
/// wanted any more, its stream is dropped here too.
async fn update_low_demand(state: &Arc<AppState>, board_id: &str, sharer: &str) {
    let rt = &state.voice_runtime;
    let skey: ParticipantKey = (board_id.to_string(), sharer.to_string());
    let native = rt.screen_native.lock().await.get(&skey).copied();
    let viewers = screen_watchers(state, board_id, sharer).await;
    let mut want: Option<ScreenSize> = None;
    {
        let views = rt.screen_view.lock().await;
        for v in &viewers {
            let limit = views.get(&(board_id.to_string(), v.clone())).copied();
            if !wants_smaller(limit, native) {
                continue;
            }
            let l = limit.unwrap();
            want = Some(match want {
                None => l,
                Some(w) => ScreenSize { height: w.height.max(l.height), fps: w.fps.max(l.fps) },
            });
        }
    }
    if let (Some(w), Some(n)) = (want, native) {
        let clamped = ScreenSize { height: w.height.min(n.height), fps: w.fps.min(n.fps) };
        want = if clamped == n { None } else { Some(clamped) };
    }
    let before = {
        let mut asked = rt.screen_low_asked.lock().await;
        let before = asked.get(&skey).copied();
        match want {
            Some(w) => asked.insert(skey.clone(), w),
            None => asked.remove(&skey),
        };
        before
    };
    if before == want {
        return;
    }
    tracing::info!("voice: asking {sharer} for a smaller version of their screen: {want:?}");
    if want.is_none() {
        rt.screen_low_sources.lock().await.remove(&skey);
        rt.screen_low_ssrc.lock().await.remove(&skey);
    }
    let w = want.unwrap_or(ScreenSize { height: 0, fps: 0 });
    crate::ws::send_to_user(
        state,
        sharer,
        serde_json::json!({ "type": "voice_screen_low", "board_id": board_id, "height": w.height, "fps": w.fps }),
    );
}

/// Someone stopped sharing: everyone watching them stops (their apps also
/// say so themselves, this just makes sure nothing keeps flowing).
pub async fn screen_stopped(state: &Arc<AppState>, board_id: &str, sharer: &str) {
    let viewers = screen_watchers(state, board_id, sharer).await;
    {
        let mut w = state.voice_runtime.screen_watch.lock().await;
        for v in &viewers {
            if let Some(set) = w.get_mut(&(board_id.to_string(), v.clone())) {
                set.remove(sharer);
            }
        }
    }
    // Their next share starts without a smaller version until asked again.
    let skey: ParticipantKey = (board_id.to_string(), sharer.to_string());
    let rt = &state.voice_runtime;
    rt.screen_low_asked.lock().await.remove(&skey);
    rt.screen_low_sources.lock().await.remove(&skey);
    rt.screen_low_ssrc.lock().await.remove(&skey);
    rt.screen_native.lock().await.remove(&skey);
    for v in viewers {
        apply_screens(state, &(board_id.to_string(), v)).await;
    }
    notify_screen_viewers(state, board_id, sharer).await; // nobody now
}

/// The screens a viewer would be sent right now, by sharer: each one's
/// smaller version if they want less than it's shared at and there is one,
/// otherwise the full one.
async fn viewer_screen_sources(rt: &VoiceRuntime, key: &ParticipantKey) -> HashMap<String, Arc<TrackLocalStaticRTP>> {
    let mut out = board_sources(&rt.screen_sources, &key.0).await;
    let limit = rt.screen_view.lock().await.get(key).copied();
    if limit.is_none() {
        return out;
    }
    let lows = board_sources(&rt.screen_low_sources, &key.0).await;
    let natives = rt.screen_native.lock().await;
    for (sharer, full) in out.iter_mut() {
        let native = natives.get(&(key.0.clone(), sharer.clone())).copied();
        if let (true, Some(low)) = (wants_smaller(limit, native), lows.get(sharer)) {
            *full = Arc::clone(low);
        }
    }
    out
}

/// Everyone's source in one of the per-participant maps, on one board.
async fn board_sources(
    map: &AsyncMutex<HashMap<ParticipantKey, Arc<TrackLocalStaticRTP>>>,
    board_id: &str,
) -> HashMap<String, Arc<TrackLocalStaticRTP>> {
    map.lock()
        .await
        .iter()
        .filter(|((b, _), _)| b == board_id)
        .map(|((_, u), t)| (u.clone(), Arc::clone(t)))
        .collect()
}

/// Brings one viewer's connection in line with the screens they're
/// watching: sections they already have are switched on or off in place
/// (replace_track — no renegotiation, nothing else on the connection is
/// touched), and a renegotiation adds a section for any screen they don't
/// have one for yet.
async fn apply_screens(state: &Arc<AppState>, key: &ParticipantKey) {
    let Some(pc) = state.voice_runtime.connections.lock().await.get(key).cloned() else { return };
    let watch = state.voice_runtime.screen_watch.lock().await.get(key).cloned().unwrap_or_default();
    let rt = &state.voice_runtime;
    let video_srcs = viewer_screen_sources(rt, key).await;
    let audio_srcs = board_sources(&rt.screen_audio_sources, &key.0).await;
    let (started, new_video) = sync_screen_slots(key, &watch, &video_srcs, &rt.screen_senders).await;
    let (_, new_audio) = sync_screen_slots(key, &watch, &audio_srcs, &rt.screen_audio_senders).await;
    if !started.is_empty() {
        let state = Arc::clone(state);
        let board_id = key.0.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            for sharer in started {
                request_screen_keyframe(&state, &board_id, &sharer).await;
            }
        });
    }
    if new_video || new_audio {
        if let Err(e) = renegotiate_one(state, key, &pc, &key.0).await {
            tracing::warn!("voice: adding a screen for {} failed: {e}", key.1);
        }
    }
}

/// One half of apply_screens (the picture, or the sound): switches this
/// viewer's existing sections on or off to match what they're watching.
/// A section whose stream is no longer the one they should get (moved to or
/// from the smaller version, or a new share) is stopped and forgotten — a
/// section can't switch streams. Returns the sharers that just started, and
/// whether a watched one has no section now (a renegotiation is needed).
async fn sync_screen_slots(
    key: &ParticipantKey,
    watch: &HashSet<String>,
    sources: &HashMap<String, Arc<TrackLocalStaticRTP>>,
    senders_map: &AsyncMutex<HashMap<ParticipantKey, HashMap<String, ScreenSlot>>>,
) -> (Vec<String>, bool) {
    let mut started = Vec::new();
    let mut retired = Vec::new();
    let mut senders = senders_map.lock().await;
    let slots = senders.entry(key.clone()).or_default();
    for (sharer, slot) in slots.iter_mut() {
        let mut want = if watch.contains(sharer) { sources.get(sharer).cloned() } else { None };
        if let Some(w) = &want {
            if !Arc::ptr_eq(w, &slot.source) {
                retired.push(sharer.clone());
                want = None; // stop this section; a new one is added
            }
        }
        let same = match (&want, &slot.playing) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            continue;
        }
        let sender = slot.transceiver.sender().await;
        let track: Option<Arc<dyn TrackLocal + Send + Sync>> =
            want.clone().map(|t| t as Arc<dyn TrackLocal + Send + Sync>);
        match sender.replace_track(track).await {
            Ok(()) => {
                if want.is_some() {
                    started.push(sharer.clone());
                }
                slot.playing = want;
            }
            Err(e) => tracing::warn!("voice: switching {sharer}'s screen for {}: {e}", key.1),
        }
    }
    for sharer in &retired {
        slots.remove(sharer);
    }
    let needs_new = watch.iter().any(|s| sources.contains_key(s) && !slots.contains_key(s));
    (started, needs_new)
}

/// Watched screens (or screen sounds) this connection has no section for.
async fn missing_screen_parts(
    rt: &VoiceRuntime,
    key: &ParticipantKey,
    board_members: &[String],
    sources: &HashMap<String, Arc<TrackLocalStaticRTP>>,
    senders_map: &AsyncMutex<HashMap<ParticipantKey, HashMap<String, ScreenSlot>>>,
) -> Vec<String> {
    let watch = rt.screen_watch.lock().await.get(key).cloned().unwrap_or_default();
    let live: Vec<String> =
        watch.into_iter().filter(|u| board_members.contains(u) && sources.contains_key(u)).collect();
    let senders = senders_map.lock().await;
    let have = senders.get(key);
    live.into_iter().filter(|u| !have.map_or(false, |h| h.contains_key(u))).collect()
}

/// Adds a send-only section (video for a screen, audio for its sound) for
/// each of `missing` to this connection, playing the stream given for them.
async fn add_screen_sections(
    pc: &Arc<RTCPeerConnection>,
    key: &ParticipantKey,
    missing: &[String],
    kind: RTPCodecType,
    sources: &HashMap<String, Arc<TrackLocalStaticRTP>>,
    senders_map: &AsyncMutex<HashMap<ParticipantKey, HashMap<String, ScreenSlot>>>,
) -> Result<Vec<String>, String> {
    let mut added = Vec::new();
    let mut senders = senders_map.lock().await;
    for other in missing {
        let Some(track) = sources.get(other) else { continue };
        let transceiver = pc
            .add_transceiver_from_kind(
                kind,
                Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, send_encodings: vec![] }),
            )
            .await
            .map_err(|e| format!("add screen {kind} section for {other}: {e}"))?;
        let track_dyn: Arc<dyn TrackLocal + Send + Sync> = Arc::clone(track) as _;
        let sender = transceiver.sender().await;
        transceiver
            .set_sender_track(sender, Some(track_dyn))
            .await
            .map_err(|e| format!("set screen {kind} track for {other}: {e}"))?;
        transceiver.set_direction(RTCRtpTransceiverDirection::Sendonly).await;
        answer_resends(&transceiver).await;
        senders.entry(key.clone()).or_default().insert(
            other.clone(),
            ScreenSlot { transceiver, source: Arc::clone(track), playing: Some(Arc::clone(track)) },
        );
        added.push(other.clone());
    }
    Ok(added)
}

/// Lets what's sent on this section be sent again to a viewer who lost some
/// of it. webrtc-rs keeps the last packets and answers a viewer's "nack" by
/// itself, but only while something reads what comes back from them — with
/// nobody reading, a lost packet stayed lost, and the picture broke up or
/// stood still until the next keyframe.
async fn answer_resends(transceiver: &Arc<RTCRtpTransceiver>) {
    let sender = transceiver.sender().await;
    tokio::spawn(async move {
        // One unreadable report isn't the end of it; a closed connection is,
        // and gives an error every time.
        let mut failed = 0;
        while failed < 10 {
            match sender.read_rtcp().await {
                Ok(_) => failed = 0,
                Err(_) => {
                    failed += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
}

/// The smaller version of a sharer's screen (their "screenlow" section),
/// made when its packets first arrive; viewers who want it are moved over.
async fn screen_low_source_for(
    state: &Arc<AppState>,
    key: &ParticipantKey,
    ssrc: u32,
    codec: RTCRtpCodecCapability,
) -> Option<Arc<TrackLocalStaticRTP>> {
    let in_call = { state.voice.lock().unwrap().get(&key.1) == Some(&key.0) };
    if !in_call {
        return None;
    }
    state.voice_runtime.screen_low_ssrc.lock().await.insert(key.clone(), ssrc);
    let (source, fresh) = {
        let mut all = state.voice_runtime.screen_low_sources.lock().await;
        match all.get(key) {
            Some(existing) if existing.codec().mime_type.eq_ignore_ascii_case(&codec.mime_type) => {
                (Arc::clone(existing), false)
            }
            _ => {
                let username = &key.1;
                // Named like the full one: to a viewer it's simply this
                // person's screen.
                let fresh = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: codec.mime_type.clone(),
                        clock_rate: codec.clock_rate,
                        channels: codec.channels,
                        sdp_fmtp_line: codec.sdp_fmtp_line.clone(),
                        rtcp_feedback: vec![],
                    },
                    format!("screen-{username}"),
                    format!("chriscord-{username}"),
                ));
                all.insert(key.clone(), Arc::clone(&fresh));
                (fresh, true)
            }
        }
    };
    if fresh {
        let state = Arc::clone(state);
        let (board_id, sharer) = key.clone();
        tokio::spawn(async move {
            for viewer in screen_watchers(&state, &board_id, &sharer).await {
                apply_screens(&state, &(board_id.clone(), viewer)).await;
            }
        });
    }
    Some(source)
}

/// The shared outgoing source for a screen share's sound — like
/// screen_source_for, for the "screenaudio" track.
async fn screen_audio_source_for(
    state: &Arc<AppState>,
    key: &ParticipantKey,
    codec: RTCRtpCodecCapability,
) -> Option<Arc<TrackLocalStaticRTP>> {
    let in_call = { state.voice.lock().unwrap().get(&key.1) == Some(&key.0) };
    if !in_call {
        return None;
    }
    let (source, fresh) = {
        let mut all = state.voice_runtime.screen_audio_sources.lock().await;
        match all.get(key) {
            Some(existing) if existing.codec().mime_type.eq_ignore_ascii_case(&codec.mime_type) => {
                (Arc::clone(existing), false)
            }
            _ => {
                let username = &key.1;
                let fresh = Arc::new(TrackLocalStaticRTP::new(
                    RTCRtpCodecCapability {
                        mime_type: codec.mime_type.clone(),
                        clock_rate: codec.clock_rate,
                        channels: codec.channels,
                        sdp_fmtp_line: codec.sdp_fmtp_line.clone(),
                        rtcp_feedback: vec![],
                    },
                    format!("screenaudio-{username}"),
                    format!("chriscord-{username}"),
                ));
                all.insert(key.clone(), Arc::clone(&fresh));
                (fresh, true)
            }
        }
    };
    if fresh {
        forget_screen_slots(state, key, false, true).await;
        let state = Arc::clone(state);
        let (board_id, sharer) = key.clone();
        tokio::spawn(async move {
            for viewer in screen_watchers(&state, &board_id, &sharer).await {
                apply_screens(&state, &(board_id.clone(), viewer)).await;
            }
        });
    }
    Some(source)
}

/// Asks a participant's camera for a fresh keyframe (RTCP PLI) — what a
/// viewer needs to start or recover its picture. At most one request per
/// camera every half second; extra ones are dropped.
pub async fn request_keyframe(state: &Arc<AppState>, board_id: &str, username: &str) {
    keyframe_request(state, board_id, username, false).await
}

/// The same for someone's screen share.
pub async fn request_screen_keyframe(state: &Arc<AppState>, board_id: &str, username: &str) {
    keyframe_request(state, board_id, username, true).await
}

async fn keyframe_request(state: &Arc<AppState>, board_id: &str, username: &str, screen: bool) {
    let key: ParticipantKey = (board_id.to_string(), username.to_string());
    {
        let mut last = if screen {
            state.voice_runtime.screen_keyframe_last.lock().await
        } else {
            state.voice_runtime.keyframe_last.lock().await
        };
        let now = Instant::now();
        if last.get(&key).map_or(false, |t| now.duration_since(*t) < Duration::from_millis(500)) {
            return;
        }
        last.insert(key.clone(), now);
    }
    // A screen's smaller version (if it's sending one) is asked too: a
    // viewer may be on either.
    let ssrcs: Vec<u32> = if screen {
        let rt = &state.voice_runtime;
        [rt.screen_ssrc.lock().await.get(&key).copied(), rt.screen_low_ssrc.lock().await.get(&key).copied()]
            .into_iter()
            .flatten()
            .collect()
    } else {
        state.voice_runtime.video_ssrc.lock().await.get(&key).copied().into_iter().collect()
    };
    if ssrcs.is_empty() {
        return;
    }
    let Some(pc) = state.voice_runtime.connections.lock().await.get(&key).cloned() else { return };
    let plis: Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>> = ssrcs
        .into_iter()
        .map(|media_ssrc| Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc }) as _)
        .collect();
    if let Err(e) = pc.write_rtcp(&plis).await {
        tracing::debug!("voice: keyframe request to {username} failed: {e}");
    }
}

/// Applies the client's answer to a server-initiated renegotiation (see
/// renegotiate_one above) — set_remote_description on the SAME, already-
/// established PeerConnection, completing that offer/answer round without
/// ever having torn anything down. If there's no matching connection
/// (e.g. it raced with the participant leaving), this is silently a
/// no-op rather than an error, same reasoning as handle_ice_candidate
/// below.
pub async fn handle_renegotiate_answer(
    state: &Arc<AppState>,
    board_id: &str,
    username: &str,
    answer_sdp: &str,
) {
    let key: ParticipantKey = (board_id.to_string(), username.to_string());
    let Some(pc) = state.voice_runtime.connections.lock().await.get(&key).cloned() else {
        tracing::warn!("voice: got a renegotiation answer from {username} but no matching connection exists");
        return;
    };
    let Ok(remote_desc) = RTCSessionDescription::answer(answer_sdp.to_string()) else {
        tracing::warn!("voice: invalid renegotiation answer SDP from {username}");
        return;
    };
    match pc.set_remote_description(remote_desc).await {
        Ok(()) => {
            tracing::info!("voice: applied {username}'s renegotiation answer successfully");
            // It took so long that someone's arrival wasn't passed on: now.
            if state.voice_runtime.reneg_missed.lock().await.remove(&key) {
                let state = Arc::clone(state);
                tokio::spawn(async move {
                    if let Err(e) = renegotiate_one(&state, &key, &pc, &key.0).await {
                        tracing::warn!("voice: catching {} up failed: {e}", key.1);
                    }
                });
            }
        }
        Err(e) => tracing::warn!("voice: set_remote_description failed for {username}'s renegotiation answer: {e}"),
    }
}

/// Applies an ICE candidate the client sent for its own (board, user)
/// connection. If there's no matching connection (e.g. it raced with a
/// refresh and got torn down), this is silently a no-op rather than an
/// error — a late-arriving candidate for a connection that no longer
/// exists is a normal, expected race in ICE trickling, not a bug.
pub async fn handle_ice_candidate(
    state: &Arc<AppState>,
    board_id: &str,
    username: &str,
    candidate: RTCIceCandidateInit,
) {
    let key: ParticipantKey = (board_id.to_string(), username.to_string());
    if let Some(pc) = state.voice_runtime.connections.lock().await.get(&key) {
        if let Err(e) = pc.add_ice_candidate(candidate).await {
            tracing::debug!("voice: add_ice_candidate failed for {username}: {e}");
        }
    }
}

/// Tears down a participant's voice connection entirely — called on an
/// explicit leave_voice, and on disconnect so a dropped connection doesn't
/// leave a dangling PeerConnection and audio source behind.
pub async fn close_participant(state: &Arc<AppState>, board_id: &str, username: &str) {
    let key: ParticipantKey = (board_id.to_string(), username.to_string());
    paused_voices().lock().unwrap().remove(&key);
    if let Some(pc) = state.voice_runtime.connections.lock().await.remove(&key) {
        let _ = pc.close().await;
    }
    state.voice_runtime.sources.lock().await.remove(&key);
    state.voice_runtime.video_sources.lock().await.remove(&key);
    state.voice_runtime.video_ssrc.lock().await.remove(&key);
    state.voice_runtime.reneg_locks.lock().await.remove(&key);
    state.voice_runtime.reneg_missed.lock().await.remove(&key);
    state.voice_runtime.keyframe_last.lock().await.remove(&key);
    forget_screen_slots(state, &key, true, true).await;
    state.voice_runtime.screen_sources.lock().await.remove(&key);
    state.voice_runtime.screen_ssrc.lock().await.remove(&key);
    state.voice_runtime.screen_keyframe_last.lock().await.remove(&key);
    state.voice_runtime.screen_senders.lock().await.remove(&key);
    state.voice_runtime.screen_audio_sources.lock().await.remove(&key);
    state.voice_runtime.screen_audio_senders.lock().await.remove(&key);
    state.voice_runtime.screen_low_sources.lock().await.remove(&key);
    state.voice_runtime.screen_low_ssrc.lock().await.remove(&key);
    state.voice_runtime.screen_low_asked.lock().await.remove(&key);
    state.voice_runtime.screen_native.lock().await.remove(&key);
    state.voice_runtime.screen_view.lock().await.remove(&key);
    let was_watching: Vec<String> = {
        let mut watch = state.voice_runtime.screen_watch.lock().await;
        let mine = watch.remove(&key).map(|s| s.into_iter().collect()).unwrap_or_default();
        for set in watch.values_mut() {
            set.remove(username);
        }
        mine
    };
    // Whoever they were watching may no longer need a smaller version, and
    // has one viewer fewer.
    for sharer in was_watching {
        update_low_demand(state, board_id, &sharer).await;
        notify_screen_viewers(state, board_id, &sharer).await;
    }
    {
        let mut attached = state.voice_runtime.video_attached.lock().await;
        attached.remove(&key);
        for set in attached.values_mut() {
            set.remove(username);
        }
    }
    // Also drop any references to this participant from everyone else's
    // attached_peers sets — otherwise, if they rejoin later (with a fresh
    // source object), renegotiation would wrongly think everyone already
    // has them attached and skip re-adding them.
    {
        let mut attached = state.voice_runtime.attached_peers.lock().await;
        attached.remove(&key);
        for set in attached.values_mut() {
            set.remove(username);
        }
    }
}
