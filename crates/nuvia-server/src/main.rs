use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::{Parser, Subcommand};
use nuvia_protocol::{
    decode_relay, hex_string, parse_hex, peer_tag, Hello, HelloAck, PeerInfo, PublicRoom,
    PublicRoomsResponse, RegisterRequest, RegisterResponse, RelayPacket, BROADCAST_TAG,
    DEFAULT_MAX_PEERS, MAX_PEERS_PER_ROOM, PEER_ID_LEN, PROTOCOL_VERSION, ROOM_ID_LEN, TOKEN_LEN,
};
use serde::Deserialize;
use serde_json::json;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct Config {
    /// HTTP API bind. In production Caddy terminates TLS and proxies here.
    http_bind: String,
    /// Public UDP port for endpoint discovery and, later, relay.
    udp_bind: String,
    /// Public URL, only used in logs and health output.
    public_url: String,
    peer_ttl_secs: u64,
    room_ttl_secs: u64,
    /// Hard cap for any room. A client may request a lower per-room limit.
    max_peers_per_room: usize,
    max_rooms: usize,
    /// Bearer token for `/v1/painel/stats`. Empty disables the statistics
    /// endpoint (the static panel page still loads and explains how to enable
    /// it). Kept out of the repository; set it in the server configuration.
    panel_token: String,
    /// Per-peer relay rate limit in bits per second (1 Mbps = 1_000_000).
    /// Zero disables the limiter. Burst is a quarter second.
    relay_limit_bps: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            http_bind: "127.0.0.1:4646".into(),
            udp_bind: "0.0.0.0:8443".into(),
            public_url: String::new(),
            peer_ttl_secs: 60,
            room_ttl_secs: 86_400,
            max_peers_per_room: MAX_PEERS_PER_ROOM as usize,
            max_rooms: 1024,
            panel_token: String::new(),
            relay_limit_bps: 1_000_000,
        }
    }
}

#[derive(Debug)]
struct Peer {
    endpoint: Option<SocketAddr>,
    local_endpoints: Vec<SocketAddr>,
    name: Option<String>,
    last_seen: Instant,
}

#[derive(Debug)]
struct Room {
    token_hash: [u8; 32],
    created: Instant,
    peers: HashMap<[u8; PEER_ID_LEN], Peer>,
    public: bool,
    has_password: bool,
    name: Option<String>,
    /// Capacity this room was created with, always `<=` the server cap.
    max_peers: usize,
    /// Relay deliveries (a broadcast to N peers counts as N packets).
    relay_packets: u64,
    relay_bytes: u64,
    relay_broadcasts: u64,
    relay_dropped: u64,
    relay_limited: u64,
    relay_last: Option<Instant>,
}

#[derive(Default)]
struct Counters {
    registrations: AtomicU64,
    hellos: AtomicU64,
    relay_rx_packets: AtomicU64,
    relay_rx_bytes: AtomicU64,
    relay_dropped: AtomicU64,
    relay_limited: AtomicU64,
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

/// Token bucket per peer public key. The same peer shares one bucket across
/// all rooms, so a client cannot multiply its allowance by joining more rooms.
struct RelayLimiter {
    rate_bps: u64,
    bytes_per_sec: f64,
    burst_bytes: f64,
    buckets: Mutex<HashMap<[u8; PEER_ID_LEN], Bucket>>,
}

impl RelayLimiter {
    fn new(rate_bps: u64) -> Self {
        let bytes_per_sec = rate_bps as f64 / 8.0;
        Self {
            rate_bps,
            bytes_per_sec,
            // Allow a quarter second of traffic as burst (at least one MTU).
            burst_bytes: (bytes_per_sec / 4.0).max(1500.0),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, peer: &[u8; PEER_ID_LEN], bytes: u64, now: Instant) -> bool {
        if self.rate_bps == 0 {
            return true;
        }
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bucket = buckets.entry(*peer).or_insert_with(|| Bucket {
            tokens: self.burst_bytes,
            last_refill: now,
        });
        let elapsed = now
            .saturating_duration_since(bucket.last_refill)
            .as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.bytes_per_sec).min(self.burst_bytes);
        bucket.last_refill = now;
        let cost = bytes as f64;
        if bucket.tokens >= cost {
            bucket.tokens -= cost;
            true
        } else {
            false
        }
    }

    fn prune(&self, older_than: Duration, now: Instant) {
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        buckets.retain(|_, bucket| now.saturating_duration_since(bucket.last_refill) < older_than);
    }
}

struct AppState {
    rooms: RwLock<HashMap<[u8; ROOM_ID_LEN], Room>>,
    config: Config,
    started: Instant,
    counters: Counters,
    relay_limiter: RelayLimiter,
}

#[derive(Parser)]
#[command(
    name = "nuvia-server",
    version,
    about = "nuvia rendezvous server (M5a: discovery and direct internet)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        http_bind: Option<String>,
        #[arg(long)]
        udp_bind: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    match cli.command {
        Command::Serve {
            config,
            http_bind,
            udp_bind,
        } => serve(config.as_deref(), http_bind, udp_bind).await,
    }
}

async fn serve(
    config_path: Option<&Path>,
    http_bind_override: Option<String>,
    udp_bind_override: Option<String>,
) -> Result<()> {
    let mut config = load_config(config_path)?;
    apply_env_overrides(&mut config);
    if let Some(value) = http_bind_override {
        config.http_bind = value;
    }
    if let Some(value) = udp_bind_override {
        config.udp_bind = value;
    }

    let state = Arc::new(AppState {
        rooms: RwLock::new(HashMap::new()),
        config: config.clone(),
        started: Instant::now(),
        counters: Counters::default(),
        relay_limiter: RelayLimiter::new(config.relay_limit_bps),
    });

    let udp = UdpSocket::bind(&config.udp_bind)
        .await
        .with_context(|| format!("binding UDP {}", config.udp_bind))?;
    tokio::spawn(udp_loop(state.clone(), udp));
    tokio::spawn(cleanup_loop(state.clone()));

    let app = Router::new()
        .route("/v1/register", post(register))
        .route("/v1/rooms", get(public_rooms))
        .route("/v1/healthz", get(health))
        .route("/painel", get(panel))
        .route("/v1/painel/stats", get(panel_stats))
        .with_state(state);

    let listener = TcpListener::bind(&config.http_bind)
        .await
        .with_context(|| format!("binding HTTP {}", config.http_bind))?;

    info!(
        http = %config.http_bind,
        udp = %config.udp_bind,
        public_url = %config.public_url,
        "nuvia-server listening"
    );

    axum::serve(listener, app).await?;
    Ok(())
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    match path {
        Some(path) if path.exists() => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        _ => Ok(Config::default()),
    }
}

fn apply_env_overrides(config: &mut Config) {
    match std::env::var("NUVIA_RELAY_LIMIT_BPS") {
        Ok(value) => match value.trim().parse::<u64>() {
            Ok(bps) => {
                config.relay_limit_bps = bps;
                info!(
                    relay_limit_bps = bps,
                    "relay limit overridden by NUVIA_RELAY_LIMIT_BPS"
                );
            }
            Err(error) => warn!(
                %error,
                value = %value,
                "ignoring invalid NUVIA_RELAY_LIMIT_BPS (expected bits per second)"
            ),
        },
        Err(std::env::VarError::NotPresent) => {}
        Err(error) => warn!(%error, "could not read NUVIA_RELAY_LIMIT_BPS"),
    }
}

/// Resolves the capacity of a new room.
///
/// A missing value preserves the legacy default of 8, while an explicit value
/// is clamped to the server's hard cap. The GUI omits the field, so it keeps
/// creating rooms with 8; the CLI can request up to 32.
fn room_max_peers(requested: Option<u16>, cap: usize) -> usize {
    requested
        .map(usize::from)
        .unwrap_or(DEFAULT_MAX_PEERS as usize)
        .clamp(2, cap.max(2))
}

async fn register(
    State(state): State<Arc<AppState>>,
    Json(request): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, (StatusCode, String)> {
    if request.protocol != PROTOCOL_VERSION {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("unsupported protocol {}", request.protocol),
        ));
    }

    let room_id = parse_hex::<ROOM_ID_LEN>(&request.room_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("room_id: {e}")))?;
    let peer_id = parse_hex::<PEER_ID_LEN>(&request.peer_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("peer_id: {e}")))?;
    let token = parse_hex::<TOKEN_LEN>(&request.token)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("token: {e}")))?;
    let token_hash = *blake3::hash(&token).as_bytes();

    let mut rooms = state.rooms.write().await;

    if !rooms.contains_key(&room_id) {
        if !request.create {
            return Err((StatusCode::NOT_FOUND, "room not found".into()));
        }
        if rooms.len() >= state.config.max_rooms {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "server room limit reached".into(),
            ));
        }
        let room_name = request.room_name.as_deref().and_then(sanitize_room_name);
        if request.public && room_name.is_none() {
            return Err((StatusCode::BAD_REQUEST, "public room needs a name".into()));
        }
        if request.public
            && room_name
                .as_ref()
                .is_some_and(|name| name.chars().count() > 64)
        {
            return Err((StatusCode::BAD_REQUEST, "room name is too long".into()));
        }
        let max_peers = room_max_peers(request.max_peers, state.config.max_peers_per_room);
        rooms.insert(
            room_id,
            Room {
                token_hash,
                created: Instant::now(),
                peers: HashMap::new(),
                public: request.public && room_name.is_some(),
                has_password: request.has_password,
                name: room_name,
                max_peers,
                relay_packets: 0,
                relay_bytes: 0,
                relay_broadcasts: 0,
                relay_dropped: 0,
                relay_limited: 0,
                relay_last: None,
            },
        );
        info!(room = %hex_string(&room_id), max_peers, "room created");
    }

    let room = rooms.get_mut(&room_id).expect("room inserted above");
    if room.token_hash != token_hash {
        return Err((StatusCode::FORBIDDEN, "invalid room token".into()));
    }

    let now = Instant::now();
    if !room.peers.contains_key(&peer_id) && room.peers.len() >= room.max_peers {
        return Err((StatusCode::CONFLICT, "room is full".into()));
    }

    let peer = room.peers.entry(peer_id).or_insert_with(|| Peer {
        endpoint: None,
        local_endpoints: Vec::new(),
        name: None,
        last_seen: now,
    });
    peer.name = request.name.clone();
    peer.local_endpoints = request
        .local_endpoints
        .iter()
        .filter_map(|value| value.parse::<SocketAddr>().ok())
        .filter(|endpoint| {
            endpoint.is_ipv4() && !endpoint.ip().is_loopback() && !endpoint.ip().is_unspecified()
        })
        .take(8)
        .collect();
    peer.last_seen = now;

    let self_endpoint = peer.endpoint.map(|value| value.to_string());
    let peers = room
        .peers
        .iter()
        .filter(|(id, _)| **id != peer_id)
        .filter_map(|(id, peer)| {
            peer.endpoint.map(|endpoint| PeerInfo {
                peer_id: hex_string(id),
                endpoint: Some(endpoint.to_string()),
                local_endpoints: peer
                    .local_endpoints
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                name: peer.name.clone(),
            })
        })
        .collect::<Vec<_>>();

    debug!(
        room = %hex_string(&room_id),
        peer = %hex_string(&peer_id),
        peers = peers.len(),
        "register"
    );

    state.counters.registrations.fetch_add(1, Ordering::Relaxed);
    Ok(Json(RegisterResponse {
        protocol: PROTOCOL_VERSION,
        room_id: hex_string(&room_id),
        self_endpoint,
        peers,
        ttl_secs: state.config.peer_ttl_secs,
    }))
}

async fn public_rooms(State(state): State<Arc<AppState>>) -> Json<PublicRoomsResponse> {
    let now = Instant::now();
    let peer_ttl = Duration::from_secs(state.config.peer_ttl_secs);
    let rooms = state.rooms.read().await;
    let mut public: Vec<PublicRoom> = rooms
        .values()
        .filter(|room| room.public)
        .filter_map(|room| {
            let name = room.name.as_ref()?;
            let peers = room
                .peers
                .values()
                .filter(|peer| now.duration_since(peer.last_seen) < peer_ttl)
                .count();
            (peers > 0).then(|| PublicRoom {
                name: name.clone(),
                has_password: room.has_password,
                peers,
                max_peers: room.max_peers,
            })
        })
        .collect();
    public.sort_by(|left, right| {
        right
            .peers
            .cmp(&left.peers)
            .then_with(|| left.name.cmp(&right.name))
    });
    public.truncate(100);
    Json(PublicRoomsResponse {
        protocol: PROTOCOL_VERSION,
        rooms: public,
    })
}

fn sanitize_room_name(value: &str) -> Option<String> {
    let name: String = value.trim().chars().filter(|ch| !ch.is_control()).collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let rooms = state.rooms.read().await;
    let peers: usize = rooms.values().map(|room| room.peers.len()).sum();
    let public = rooms.values().filter(|room| room.public).count();
    Json(json!({
        "status": "ok",
        "protocol": PROTOCOL_VERSION,
        "rooms": rooms.len(),
        "public_rooms": public,
        "peers": peers,
        "public_url": state.config.public_url,
    }))
}

async fn panel() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(include_str!("panel.html")),
    )
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(presented) = value.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(presented.as_bytes(), token.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

async fn panel_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, &'static str)> {
    if state.config.panel_token.is_empty() {
        return Err((StatusCode::NOT_FOUND, "panel disabled"));
    }
    if !authorized(&headers, &state.config.panel_token) {
        return Err((StatusCode::UNAUTHORIZED, "invalid panel token"));
    }

    let now = Instant::now();
    let rooms = state.rooms.read().await;
    let mut room_rows = Vec::with_capacity(rooms.len());
    let mut peers = 0usize;
    let mut public = 0usize;
    let (mut forwarded_packets, mut forwarded_bytes, mut broadcasts) = (0u64, 0u64, 0u64);
    let mut limited = 0u64;
    for (id, room) in rooms.iter() {
        peers += room.peers.len();
        if room.public {
            public += 1;
        }
        forwarded_packets += room.relay_packets;
        forwarded_bytes += room.relay_bytes;
        broadcasts += room.relay_broadcasts;
        limited += room.relay_limited;
        let row = json!({
            "id": hex_string(&id[..6]),
            "name": room.name,
            "public": room.public,
            "has_password": room.has_password,
            "peers": room.peers.len(),
            "max_peers": room.max_peers,
            "age_secs": now.duration_since(room.created).as_secs(),
            "last_activity_secs": room
                .relay_last
                .map(|at| now.duration_since(at).as_secs()),
            "relay_packets": room.relay_packets,
            "relay_bytes": room.relay_bytes,
            "relay_broadcasts": room.relay_broadcasts,
            "relay_dropped": room.relay_dropped,
            "relay_limited": room.relay_limited,
        });
        room_rows.push((room.relay_bytes, room.peers.len(), row));
    }
    room_rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2["id"].as_str().cmp(&b.2["id"].as_str()))
    });
    let room_list = room_rows
        .into_iter()
        .map(|(_, _, row)| row)
        .collect::<Vec<_>>();

    Ok(Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL_VERSION,
        "uptime_secs": state.started.elapsed().as_secs(),
        "public_url": state.config.public_url,
        "rooms": rooms.len(),
        "public_rooms": public,
        "peers": peers,
        "max_peers_per_room": state.config.max_peers_per_room,
        "max_rooms": state.config.max_rooms,
        "relay_limit_bps": state.config.relay_limit_bps,
        "relay": {
            "rx_packets": state.counters.relay_rx_packets.load(Ordering::Relaxed),
            "rx_bytes": state.counters.relay_rx_bytes.load(Ordering::Relaxed),
            "forwarded_packets": forwarded_packets,
            "forwarded_bytes": forwarded_bytes,
            "broadcasts": broadcasts,
            "dropped": state.counters.relay_dropped.load(Ordering::Relaxed),
            "limited": limited,
        },
        "counters": {
            "registrations": state.counters.registrations.load(Ordering::Relaxed),
            "hellos": state.counters.hellos.load(Ordering::Relaxed),
        },
        "host": host_metrics(),
        "room_list": room_list,
    })))
}

fn host_metrics() -> serde_json::Value {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut load_fields = load
        .split_whitespace()
        .filter_map(|value| value.parse::<f64>().ok());
    let load1 = load_fields.next().unwrap_or(0.0);
    let load5 = load_fields.next().unwrap_or(0.0);
    let load15 = load_fields.next().unwrap_or(0.0);

    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut mem_total = 0u64;
    let mut mem_available = 0u64;
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            mem_total = parse_kib(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_available = parse_kib(rest);
        }
    }

    let process_rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmRSS:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|value| value.parse::<u64>().ok())
            })
        })
        .unwrap_or(0)
        * 1024;

    let host_uptime = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(0.0) as u64;
    let (net_rx, net_tx) = network_bytes();

    json!({
        "load1": load1,
        "load5": load5,
        "load15": load15,
        "mem_total": mem_total,
        "mem_available": mem_available,
        "process_rss": process_rss,
        "net_rx": net_rx,
        "net_tx": net_tx,
        "uptime_secs": host_uptime,
    })
}

fn parse_kib(value: &str) -> u64 {
    value
        .split_whitespace()
        .next()
        .and_then(|number| number.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

fn default_interface() -> Option<String> {
    let route = std::fs::read_to_string("/proc/net/route").ok()?;
    for line in route.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let Some(interface) = parts.next() else {
            continue;
        };
        let Some(destination) = parts.next() else {
            continue;
        };
        if destination == "00000000" {
            return Some(interface.to_string());
        }
    }
    None
}

fn network_bytes() -> (u64, u64) {
    let Some(interface) = default_interface() else {
        return (0, 0);
    };
    let Ok(dev) = std::fs::read_to_string("/proc/net/dev") else {
        return (0, 0);
    };
    for line in dev.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name.trim() != interface {
            continue;
        }
        let fields = rest.split_whitespace().collect::<Vec<_>>();
        let rx = fields
            .first()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let tx = fields
            .get(8)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        return (rx, tx);
    }
    (0, 0)
}

async fn udp_loop(state: Arc<AppState>, socket: UdpSocket) {
    let mut buffer = [0u8; 2048];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((length, source)) => {
                if let Ok(hello) = Hello::decode(&buffer[..length]) {
                    let ack = handle_hello(&state, hello, source).await;
                    if let Err(error) = socket.send_to(&ack.encode(), source).await {
                        warn!(%source, %error, "could not send hello ack");
                    }
                    continue;
                }

                if let Ok(relay) = decode_relay(&buffer[..length]) {
                    if relay.inner.len() > 1600 {
                        debug!(%source, length, "ignoring oversized relay packet");
                        continue;
                    }
                    let destinations = handle_relay(&state, &relay, source).await;
                    if destinations.is_empty() {
                        debug!(%source, "relay packet dropped");
                    }
                    for (inner, destination) in destinations {
                        if let Err(error) = socket.send_to(&inner, destination).await {
                            warn!(%destination, %error, "could not forward relay packet");
                        }
                    }
                    continue;
                }

                debug!(%source, length, "ignoring unknown UDP packet");
            }
            Err(error) => {
                warn!(%error, "UDP receive failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle_hello(state: &AppState, hello: Hello, source: SocketAddr) -> HelloAck {
    state.counters.hellos.fetch_add(1, Ordering::Relaxed);
    let token_hash = *blake3::hash(&hello.token).as_bytes();
    let mut rooms = state.rooms.write().await;

    let Some(room) = rooms.get_mut(&hello.room_id) else {
        return HelloAck::room_not_found();
    };
    if room.token_hash != token_hash {
        return HelloAck::invalid_token();
    }

    if !room.peers.contains_key(&hello.peer_id) && room.peers.len() >= room.max_peers {
        return HelloAck::room_full();
    }

    let now = Instant::now();
    let peer = room.peers.entry(hello.peer_id).or_insert_with(|| Peer {
        endpoint: None,
        local_endpoints: Vec::new(),
        name: None,
        last_seen: now,
    });
    peer.endpoint = Some(source);
    peer.last_seen = now;

    debug!(
        room = %hex_string(&hello.room_id),
        peer = %hex_string(&hello.peer_id),
        %source,
        "hello"
    );
    HelloAck::ok()
}

async fn handle_relay(
    state: &AppState,
    relay: &RelayPacket<'_>,
    source: SocketAddr,
) -> Vec<(Vec<u8>, SocketAddr)> {
    let received = relay.inner.len() as u64;
    state
        .counters
        .relay_rx_packets
        .fetch_add(1, Ordering::Relaxed);
    state
        .counters
        .relay_rx_bytes
        .fetch_add(received, Ordering::Relaxed);
    let token_hash = *blake3::hash(&relay.token).as_bytes();
    let mut rooms = state.rooms.write().await;

    let Some(room) = rooms.get_mut(&relay.room_id) else {
        state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
        return Vec::new();
    };
    if room.token_hash != token_hash || relay.dst == relay.src {
        room.relay_dropped += 1;
        state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
        return Vec::new();
    }

    let Some(src_id) = room
        .peers
        .keys()
        .find(|id| peer_tag(id) == relay.src)
        .copied()
    else {
        room.relay_dropped += 1;
        state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
        return Vec::new();
    };

    let now = Instant::now();
    if let Some(peer) = room.peers.get_mut(&src_id) {
        peer.endpoint = Some(source);
        peer.last_seen = now;
    }

    if relay.dst == BROADCAST_TAG {
        let destinations = room
            .peers
            .iter()
            .filter(|(id, _)| **id != src_id)
            .filter_map(|(_, peer)| peer.endpoint)
            .collect::<Vec<_>>();
        debug!(
            room = %hex_string(&relay.room_id),
            src = %hex_string(&relay.src),
            peers = destinations.len(),
            bytes = relay.inner.len(),
            "relay broadcast"
        );
        if destinations.is_empty() {
            room.relay_dropped += 1;
            state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        let deliveries = destinations.len() as u64;
        let cost = received.saturating_mul(deliveries);
        if !state.relay_limiter.allow(&src_id, cost, now) {
            room.relay_dropped += 1;
            room.relay_limited += 1;
            state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
            state.counters.relay_limited.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        room.relay_packets += deliveries;
        room.relay_bytes += received * deliveries;
        room.relay_broadcasts += 1;
        room.relay_last = Some(now);
        return destinations
            .into_iter()
            .map(|endpoint| (relay.inner.to_vec(), endpoint))
            .collect();
    }

    let Some(dst_endpoint) = room.peers.iter().find_map(|(id, peer)| {
        if peer_tag(id) == relay.dst {
            peer.endpoint
        } else {
            None
        }
    }) else {
        room.relay_dropped += 1;
        state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
        return Vec::new();
    };
    if !state.relay_limiter.allow(&src_id, received, now) {
        room.relay_dropped += 1;
        room.relay_limited += 1;
        state.counters.relay_dropped.fetch_add(1, Ordering::Relaxed);
        state.counters.relay_limited.fetch_add(1, Ordering::Relaxed);
        return Vec::new();
    }
    room.relay_packets += 1;
    room.relay_bytes += received;
    room.relay_last = Some(now);

    debug!(
        room = %hex_string(&relay.room_id),
        src = %hex_string(&relay.src),
        dst = %hex_string(&relay.dst),
        %dst_endpoint,
        bytes = relay.inner.len(),
        "relay"
    );

    vec![(relay.inner.to_vec(), dst_endpoint)]
}

async fn cleanup_loop(state: Arc<AppState>) {
    let peer_ttl = Duration::from_secs(state.config.peer_ttl_secs);
    let room_ttl = Duration::from_secs(state.config.room_ttl_secs);

    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let now = Instant::now();
        let mut rooms = state.rooms.write().await;
        rooms.retain(|_, room| {
            room.peers
                .retain(|_, peer| now.duration_since(peer.last_seen) < peer_ttl);
            !room.peers.is_empty() || now.duration_since(room.created) < room_ttl
        });
        drop(rooms);
        state.relay_limiter.prune(Duration::from_secs(600), now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_names_are_trimmed_and_sanitized() {
        assert_eq!(sanitize_room_name("  casa  ").as_deref(), Some("casa"));
        assert_eq!(sanitize_room_name("a\nb").as_deref(), Some("ab"));
        assert_eq!(sanitize_room_name("   "), None);
        assert_eq!(sanitize_room_name(&"x".repeat(80)).unwrap().len(), 80);
    }

    #[test]
    fn room_capacity_keeps_the_legacy_default_and_clamps() {
        assert_eq!(room_max_peers(None, 32), 8);
        assert_eq!(room_max_peers(Some(16), 32), 16);
        assert_eq!(room_max_peers(Some(32), 32), 32);
        assert_eq!(room_max_peers(Some(64), 32), 32);
        assert_eq!(room_max_peers(Some(1), 32), 2);
        assert_eq!(room_max_peers(Some(16), 8), 8);
    }

    #[test]
    fn relay_limiter_caps_each_peer_independently() {
        let limiter = RelayLimiter::new(8_000); // 1,000 bytes/s, 1,500-byte burst
        let now = Instant::now();
        let alice = [1u8; PEER_ID_LEN];
        let bob = [2u8; PEER_ID_LEN];

        assert!(limiter.allow(&alice, 1400, now));
        assert!(!limiter.allow(&alice, 500, now));
        assert!(limiter.allow(&bob, 1400, now));

        let later = now + Duration::from_secs(1);
        assert!(limiter.allow(&alice, 500, later));
        assert!(!limiter.allow(&alice, 601, later));

        let unlimited = RelayLimiter::new(0);
        assert!(unlimited.allow(&alice, 1_000_000, now));
    }
}
