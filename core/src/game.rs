//! Reads from the game's own servers with the session the latest game log
//! supplies: account progress, gacha history, TGW points and song progress.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bytes::{Buf, Bytes};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::proto::{Field, FormatError, Reader};
use crate::save::{region_of_profile, DocumentKind, GameRelease, GameSave, SaveDocument};

pub const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Region {
    Jp,
    Hmt,
    En,
    Ko,
}

impl Region {
    pub fn id(self) -> &'static str {
        match self {
            Region::Jp => "jp",
            Region::Hmt => "global-hmt",
            Region::En => "global-en",
            Region::Ko => "global-kr",
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Region::Jp => "api.bang-dream-on.jp",
            Region::Hmt => "l14-prod-hk-all-gs-sirius.gamerfusiontech.com",
            Region::En => "l14-prod-va-all-gs-sirius.bilibiligame.net",
            Region::Ko => "l14-prod-kr-all-gs-sirius.bilibiligame.net",
        }
    }

    pub fn of(save: &GameSave) -> Option<Self> {
        Self::of_profile(&save.profile_id, save.release)
    }

    /// A logged-in player's region, from the 11-digit ID or the installed release.
    pub fn of_profile(profile_id: &str, release: Option<GameRelease>) -> Option<Self> {
        match region_of_profile(profile_id) {
            Some("jp") => Some(Region::Jp),
            Some("tw") => Some(Region::Hmt),
            Some("en") => Some(Region::En),
            Some("kr") => Some(Region::Ko),
            _ if release == Some(GameRelease::Jp) => Some(Region::Jp),
            _ => None,
        }
    }
}

/// The in-memory player session a device log supplies.
#[derive(Clone)]
pub struct Session {
    player_id: String,
    credential: String,
    device_id: Option<String>,
    bid: Option<String>,
    client_version: String,
    ios: Option<bool>,
}

impl Session {
    fn metadata(&self) -> Vec<(&'static str, String)> {
        let mut out = vec![("x-player-id", self.player_id.clone()), ("x-player-credential", self.credential.clone())];
        if let Some(device) = &self.device_id {
            out.push(("x-device-id", device.clone()));
        }
        if let Some(bid) = &self.bid {
            out.push(("x-player-bid", bid.clone()));
        }
        out
    }

    /// Restores the selected account's own session from its local Persist document.
    pub fn from_save(save: &GameSave) -> Option<Self> {
        let saved = save.documents.get(&DocumentKind::Persist)?.data.get("_certification")?;
        let player_id = save.session_player_id()?;
        let credential = saved.get("_authorizationKey")?.as_str()?;
        let token = |value: &str, max| !value.is_empty() && value.len() <= max
            && value.bytes().all(|byte| (33..=126).contains(&byte));
        if !token(player_id, 128) || !token(credential, 512) { return None; }
        Some(Self {
            player_id: player_id.to_owned(),
            credential: credential.to_owned(),
            device_id: saved.get("_deviceId").and_then(Value::as_str).filter(|value| token(value, 128)).map(str::to_owned),
            bid: None,
            client_version: String::new(),
            ios: save.source.starts_with("AppDomain-").then_some(true),
        })
    }

    pub fn uses_same_credentials(&self, other: &Self) -> bool {
        self.player_id == other.player_id && self.credential == other.credential && self.device_id == other.device_id
    }

    pub fn from_log(log: &crate::device_log::GameLogSession) -> Self {
        Self {
            player_id: log.player_id.clone(),
            credential: log.credential.clone(),
            device_id: log.device_id.clone(),
            bid: log.bid.clone(),
            client_version: log.client_version.clone(),
            ios: log.ios,
        }
    }
}


#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct GameError(pub &'static str);

impl From<FormatError> for GameError {
    fn from(_: FormatError) -> Self {
        GameError("history_response_invalid")
    }
}

/// An HTTP proxy for the game's hosts, as the platform names it.
#[derive(Clone, Debug)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
}

struct Response {
    status: Option<u32>,
    message: String,
    metadata: HashMap<String, String>,
    body: Vec<u8>,
}

/// Web PKI roots with the ring provider, shared by every HTTPS request the app makes.
pub(crate) fn tls_roots() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            Arc::new(
                rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                    .with_safe_default_protocol_versions()
                    .expect("protocol versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .expect("protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"h2".to_vec()];
            Arc::new(config)
        })
        .clone()
}

/// Every resolved address in turn, IPv4 first, each with its own time limit,
/// so one unroutable address cannot use up the whole attempt. When none
/// answers, as when a VPN's fake-IP table has lost the name, the addresses
/// from DNS over HTTPS are tried as well.
async fn direct(host: &str) -> std::io::Result<TcpStream> {
    let mut addresses: Vec<std::net::SocketAddr> = match tokio::net::lookup_host((host, 443)).await {
        Ok(found) => found.collect(),
        Err(error) => {
            log::warn!("game resolve {host}: {error}");
            Vec::new()
        }
    };
    addresses.sort_by_key(|address| address.is_ipv6());
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
    if let Some(stream) = first_answering(host, &addresses, &mut last).await {
        return Ok(stream);
    }
    let fallback: Vec<_> = resolve_over_https(host).await.into_iter().filter(|address| !addresses.contains(address)).collect();
    first_answering(host, &fallback, &mut last).await.ok_or(last)
}

async fn first_answering(host: &str, addresses: &[std::net::SocketAddr], last: &mut std::io::Error) -> Option<TcpStream> {
    for &address in addresses {
        match tokio::time::timeout(Duration::from_secs(6), TcpStream::connect(address)).await {
            Ok(Ok(stream)) => return Some(stream),
            Ok(Err(error)) => {
                log::warn!("game connect {host} {address}: {error}");
                *last = error;
            }
            Err(_) => {
                log::warn!("game connect {host} {address}: timed out");
                *last = std::io::Error::from(std::io::ErrorKind::TimedOut);
            }
        }
    }
    None
}

pub(crate) async fn resolve_over_https(host: &str) -> Vec<std::net::SocketAddr> {
    for server in ["223.5.5.5", "8.8.8.8"] {
        let url = format!("https://{server}/resolve?name={host}&type=A");
        let Ok(Ok(body)) = tokio::time::timeout(Duration::from_secs(5), crate::http::get(&url, 64 * 1024)).await else { continue };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) else { continue };
        let found: Vec<_> = value["Answer"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|answer| answer["type"] == 1)
            .filter_map(|answer| answer["data"].as_str()?.parse::<std::net::Ipv4Addr>().ok())
            .map(|ip| std::net::SocketAddr::from((ip, 443)))
            .collect();
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// A tunnel to `host:port` through an HTTP proxy.
pub(crate) async fn connect_through(proxy: &Proxy, host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
    stream.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes()).await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err(std::io::Error::other("proxy"));
        }
        head.push(stream.read_u8().await?);
    }
    let line = String::from_utf8_lossy(&head);
    if !line.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2')) {
        return Err(std::io::Error::other("proxy"));
    }
    Ok(stream)
}

async fn connect(host: &str, proxy: Option<&Proxy>) -> std::io::Result<TcpStream> {
    let Some(proxy) = proxy else {
        return direct(host).await;
    };
    let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
    stream
        .write_all(format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n").as_bytes())
        .await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err(std::io::Error::other("proxy"));
        }
        let byte = stream.read_u8().await?;
        head.push(byte);
    }
    let line = String::from_utf8_lossy(&head);
    if !line.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2')) {
        return Err(std::io::Error::other("proxy"));
    }
    Ok(stream)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(value) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn unary(
    region: Region,
    method: &str,
    metadata: &[(&str, String)],
    timeout: Duration,
    proxy: Option<&Proxy>,
) -> Result<Response, GameError> {
    let network = GameError("history_network_error");
    let host = region.host();
    let failed = |stage: &str, error: &dyn std::fmt::Display| {
        log::warn!("game {stage} {host}: {error}");
        GameError("history_network_error")
    };
    let tcp = tokio::time::timeout(Duration::from_secs(20), connect(host, proxy))
        .await
        .map_err(|error| failed("connect", &error))?
        .map_err(|error| failed("connect", &error))?;
    let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|error| failed("name", &error))?;
    let tls = tokio_rustls::TlsConnector::from(tls_config()).connect(name, tcp).await.map_err(|error| failed("tls", &error))?;
    let exchange = async {
        let (client, connection) = h2::client::handshake(tls).await.map_err(|error| failed("h2", &error))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut client = client.ready().await.map_err(|_| GameError("history_network_error"))?;
        let mut request = http::Request::builder()
            .method("POST")
            .uri(format!("https://{host}/{method}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("grpc-accept-encoding", "identity")
            .header("grpc-timeout", format!("{}m", timeout.as_millis()))
            .header("user-agent", "grpc-rust/haneoka-app");
        for (key, value) in metadata {
            request = request.header(*key, value);
        }
        let request = request.body(()).map_err(|_| GameError("history_network_error"))?;
        let (response, mut send) = client.send_request(request, false).map_err(|_| GameError("history_network_error"))?;
        send.send_data(Bytes::from_static(&[0, 0, 0, 0, 0]), true).map_err(|_| GameError("history_network_error"))?;
        let response = response.await.map_err(|error| failed("response", &error))?;
        let (parts, mut body) = response.into_parts();
        let mut collected = HashMap::new();
        for (key, value) in &parts.headers {
            if let Ok(value) = value.to_str() {
                collected.insert(key.as_str().to_owned(), value.to_owned());
            }
        }
        let mut data = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.map_err(|_| GameError("history_network_error"))?;
            let _ = body.flow_control().release_capacity(chunk.len());
            if data.len() + chunk.len() > RESPONSE_LIMIT + 5 {
                return Err(GameError("history_response_invalid"));
            }
            data.extend_from_slice(chunk.chunk());
        }
        if let Ok(Some(trailers)) = body.trailers().await {
            for (key, value) in &trailers {
                if let Ok(value) = value.to_str() {
                    collected.insert(key.as_str().to_owned(), value.to_owned());
                }
            }
        }
        let status = collected.get("grpc-status").and_then(|s| s.parse().ok());
        let message = collected.get("grpc-message").map(|m| percent_decode(m)).unwrap_or_default();
        let body = if status == Some(0) && data.len() >= 5 {
            if data[0] != 0 {
                return Err(GameError("history_response_invalid"));
            }
            let size = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
            if size > RESPONSE_LIMIT || data.len() < 5 + size {
                return Err(GameError("history_response_invalid"));
            }
            data[5..5 + size].to_vec()
        } else {
            Vec::new()
        };
        Ok(Response { status, message, metadata: collected, body })
    };
    tokio::time::timeout(timeout + Duration::from_secs(5), exchange).await.map_err(|_| network)?
}

const PERMISSION_DENIED: u32 = 7;
const UNAUTHENTICATED: u32 = 16;
const UNAVAILABLE: u32 = 14;
const DEADLINE: u32 = 4;
const CANCELLED: u32 = 1;
const DATA_LOSS: u32 = 15;
const MASTER_VERSION_RPC: &str = "app.masterdata.MasterdataService/Version";
const JP_STORE_VERSION: &str = "https://itunes.apple.com/lookup?id=6771716739&country=JP";

fn versions() -> &'static Mutex<HashMap<(Region, bool), String>> {
    static VERSIONS: OnceLock<Mutex<HashMap<(Region, bool), String>>> = OnceLock::new();
    VERSIONS.get_or_init(Default::default)
}

fn version_key(version: &str) -> Option<[u32; 5]> {
    if version.len() > 32 || !version.contains('.') {
        return None;
    }
    let mut key = [0; 5];
    for (index, part) in version.split('.').enumerate() {
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *key.get_mut(index)? = part.parse().ok()?;
    }
    Some(key)
}

fn base_metadata(region: Region, version: Option<&str>, ios: bool) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if region == Region::Jp {
        out.push(("x-platform", if ios { "iOS" } else { "Android" }.to_owned()));
    }
    if let Some(version) = version {
        out.push(("x-client-version", version.to_owned()));
    }
    out
}

async fn master_version(
    region: Region, version: Option<&str>, ios: bool, proxy: Option<&Proxy>,
) -> Result<Response, GameError> {
    for attempt in 0..2 {
        let response = unary(region, MASTER_VERSION_RPC, &base_metadata(region, version, ios), Duration::from_secs(10), proxy).await;
        let response = match response {
            Ok(response) => response,
            Err(_) if attempt == 0 => continue,
            Err(error) => return Err(error),
        };
        if matches!(response.status, Some(PERMISSION_DENIED | UNAUTHENTICATED)) || response.message == "authentication failed" {
            return Err(GameError("history_service_unavailable"));
        }
        match response.status {
            Some(UNAVAILABLE) if attempt == 0 => continue,
            Some(UNAVAILABLE | DEADLINE | CANCELLED) => return Err(GameError("history_network_error")),
            Some(DATA_LOSS) => return Err(GameError("history_response_invalid")),
            _ => return Ok(response),
        }
    }
    Err(GameError("history_version_unavailable"))
}

fn jp_client_from_master(body: &[u8]) -> Option<String> {
    let mut reader = Reader::new(body);
    while let Some((field, value)) = reader.next().ok()? {
        if let (1, Field::Bytes(path)) = (field, value) {
            let generation = std::str::from_utf8(path).ok()?.split('/').next()?;
            if generation.split('.').count() >= 3 && version_key(generation).is_some() {
                return Some(generation.split('.').take(3).collect::<Vec<_>>().join("."));
            }
        }
    }
    None
}

async fn jp_store_client_version() -> Option<String> {
    let (status, body) = tokio::time::timeout(
        Duration::from_secs(4), crate::http::request("GET", JP_STORE_VERSION, &[], None, 64 * 1024),
    ).await.ok()?.ok()?;
    if status != 200 {
        return None;
    }
    let data: Value = serde_json::from_slice(&body).ok()?;
    let app = data["results"].as_array()?.iter()
        .find(|app| app["bundleId"].as_str() == Some(GameRelease::Jp.package_id()))?;
    let version = app["version"].as_str()?;
    version_key(version)?;
    Some(version.to_owned())
}

async fn jp_master_version(version: Option<&str>, ios: bool, proxy: Option<&Proxy>) -> Result<Response, GameError> {
    tokio::time::timeout(Duration::from_secs(5), master_version(Region::Jp, version, ios, proxy))
        .await.map_err(|_| GameError("history_network_error"))?
}

async fn verify_jp_client(version: String, ios: bool, proxy: Option<&Proxy>) -> Result<String, GameError> {
    if jp_master_version(Some(&version), ios, proxy).await?.status == Some(0) {
        Ok(version)
    } else {
        Err(GameError("history_version_unavailable"))
    }
}

async fn discover_jp(ios: bool, proxy: Option<&Proxy>, rejected: Option<&str>) -> Result<String, GameError> {
    let master = jp_master_version(None, ios, proxy).await;
    let rejected = rejected.and_then(version_key);
    let candidate = master.as_ref().ok().and_then(|response| jp_client_from_master(&response.body))
        .filter(|version| version_key(version) != rejected);
    let mut failure = master.err().unwrap_or(GameError("history_version_unavailable"));
    // The Master generation can differ from the store version during an update.
    // The JP API must accept whichever candidate we use for this platform.
    if let Some(version) = &candidate {
        match verify_jp_client(version.clone(), ios, proxy).await {
            Ok(version) => return Ok(version),
            Err(error) => failure = error,
        }
    }
    if let Some(version) = jp_store_client_version().await {
        let key = version_key(&version);
        if key != rejected && key != candidate.as_deref().and_then(version_key) {
            return verify_jp_client(version, ios, proxy).await;
        }
    }
    Err(failure)
}

async fn discover(region: Region, ios: bool, proxy: Option<&Proxy>, rejected: Option<&str>) -> Result<String, GameError> {
    if region == Region::Jp {
        return discover_jp(ios, proxy, rejected).await;
    }
    let response = master_version(region, Some("0.0.0"), ios, proxy).await?;
    let rejected = rejected.and_then(version_key);
    response.metadata.get("x-client-recommended-version")
        .filter(|version| version_key(version).is_some_and(|key| Some(key) != rejected))
        .cloned().ok_or(GameError("history_version_unavailable"))
}

async fn authenticated(session: &Session, region: Region, method: &str, proxy: Option<&Proxy>) -> Result<(Vec<u8>, String), GameError> {
    let ios = session.ios.unwrap_or(cfg!(target_os = "ios"));
    let logged_version = version_key(&session.client_version);
    let cached = versions().lock().unwrap().get(&(region, ios))
        .filter(|cached| version_key(cached) >= logged_version).cloned();
    let mut version = match cached {
        Some(version) => version,
        None if logged_version.is_some() => session.client_version.clone(),
        None => discover(region, ios, proxy, None).await?,
    };
    for attempt in 0..2 {
        let mut metadata = base_metadata(region, Some(&version), ios);
        metadata.extend(session.metadata());
        let response = unary(region, method, &metadata, Duration::from_secs(25), proxy).await?;
        match response.status {
            Some(0) => {
                versions().lock().unwrap().insert((region, ios), version.clone());
                return Ok((response.body, version));
            }
            _ if response.message == "client update required" => {
                let rejected = version_key(&version);
                let replacement = {
                    let mut cached = versions().lock().unwrap();
                    if cached.get(&(region, ios)).is_some_and(|known| version_key(known) == rejected) {
                        cached.remove(&(region, ios));
                    }
                    cached.get(&(region, ios)).cloned()
                };
                if attempt != 0 {
                    return Err(GameError("history_version_unavailable"));
                }
                version = match replacement {
                    Some(current) => current,
                    None => discover(region, ios, proxy, Some(&version)).await?,
                };
            }
            _ if response.status == Some(UNAUTHENTICATED) || response.message == "authentication failed" => {
                return Err(GameError("history_session_expired"))
            }
            Some(PERMISSION_DENIED) => return Err(GameError("history_service_unavailable")),
            Some(DATA_LOSS) => return Err(GameError("history_response_invalid")),
            _ => return Err(GameError("history_network_error")),
        }
    }
    Err(GameError("history_version_unavailable"))
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The key the website files an account's history under.
pub fn history_key(save: &GameSave) -> Option<String> {
    let region = Region::of(save)?;
    let save_key = sha(&format!("{}:{}", save.server().unwrap_or("unknown"), save.profile_id));
    Some(format!("{save_key}-{}", region.id()))
}

fn scalars(bytes: &[u8], fields: &[u64]) -> Result<HashMap<u64, u64>, FormatError> {
    let mut values = HashMap::new();
    let mut reader = Reader::new(bytes);
    while let Some((number, field)) = reader.next()? {
        if fields.contains(&number) {
            let Field::Varint(value) = field else { return Err(FormatError("history_field")) };
            if values.insert(number, value).is_some() || (value as i64) < 0 {
                return Err(FormatError("history_field"));
            }
        }
    }
    Ok(values)
}

fn amount(value: Option<u64>, maximum: u64) -> Result<Value, FormatError> {
    match value {
        None => Ok(Value::Null),
        Some(v) if v <= maximum => Ok(json!(v)),
        _ => Err(FormatError("history_amount")),
    }
}

fn identifier(value: Option<u64>) -> Value {
    value.map(|v| Value::String(v.to_string())).unwrap_or(Value::Null)
}

fn prize(bytes: &[u8], legacy: bool) -> Result<Value, FormatError> {
    let values = scalars(bytes, if legacy { &[1, 2, 3] } else { &[1, 2] })?;
    let converted = values.get(&if legacy { 3 } else { 2 }).copied().unwrap_or(0);
    if converted > 1 {
        return Err(FormatError("history_prize"));
    }
    Ok(json!({ "prizeId": values.get(&1).copied().unwrap_or(0).to_string(), "converted": converted == 1 }))
}

const MAX_TIME: u64 = 253402271999;
const MAX_AMOUNT: u64 = 2147483647;

/// The `haneoka-gacha-history-v1` snapshot for one GachaService/History response.
pub fn decode_history(bytes: &[u8], server: &str, client_version: &str, account_key: Option<&str>) -> Result<Value, FormatError> {
    if bytes.len() > RESPONSE_LIMIT {
        return Err(FormatError("history_size"));
    }
    let (mut legacy, mut raw) = (Vec::new(), Vec::new());
    let mut reader = Reader::new(bytes);
    while let Some((number, field)) = reader.next()? {
        if number == 1 || number == 2 {
            let Field::Bytes(value) = field else { return Err(FormatError("history_field")) };
            let target = if number == 1 { &mut legacy } else { &mut raw };
            target.push(value);
            if target.len() > 100000 {
                return Err(FormatError("history_size"));
            }
        }
    }
    if !bytes.is_empty() && legacy.is_empty() && raw.is_empty() {
        return Err(FormatError("history_response"));
    }
    let mut batches = Vec::new();
    let mut count = 0;
    for row in &raw {
        let values = scalars(row, &[1, 2, 3, 4, 5, 6])?;
        let mut prizes = Vec::new();
        let mut inner = Reader::new(row);
        while let Some((number, field)) = inner.next()? {
            if number == 7 {
                let Field::Bytes(value) = field else { return Err(FormatError("history_prize")) };
                count += 1;
                if count > 250000 {
                    return Err(FormatError("history_prize"));
                }
                prizes.push(prize(value, false)?);
            }
        }
        if prizes.is_empty() {
            return Err(FormatError("history_batch"));
        }
        batches.push(json!({
            "poolId": identifier(values.get(&1).copied()),
            "productId": identifier(values.get(&2).copied().filter(|&v| v != 0)),
            "executedAt": amount(values.get(&6).copied().filter(|&v| v != 0), MAX_TIME)?,
            "freeGems": amount(Some(values.get(&3).copied().unwrap_or(0)), MAX_AMOUNT)?,
            "paidGems": amount(Some(values.get(&4).copied().unwrap_or(0)), MAX_AMOUNT)?,
            "tickets": amount(Some(values.get(&5).copied().unwrap_or(0)), MAX_AMOUNT)?,
            "prizes": prizes,
        }));
    }
    if raw.is_empty() {
        for row in &legacy {
            let values = scalars(row, &[1, 2, 3])?;
            batches.push(json!({
                "poolId": null,
                "productId": null,
                "executedAt": amount(values.get(&2).copied().filter(|&v| v != 0), MAX_TIME)?,
                "freeGems": null,
                "paidGems": null,
                "tickets": null,
                "prizes": [prize(row, true)?],
            }));
        }
    }
    let mut source = json!({ "server": server, "clientVersion": client_version });
    if let Some(key) = account_key {
        source["accountKey"] = json!(key);
    }
    Ok(json!({
        "schema": "haneoka-gacha-history-v1",
        "source": source,
        "queriedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "historyKind": if !raw.is_empty() { "execution" } else if !legacy.is_empty() { "legacy" } else { "empty" },
        "legacyOmittedCount": if raw.is_empty() { 0 } else { legacy.len() },
        "coverage": { "scope": "server-returned", "retentionDays": null, "orderWithinBatch": null },
        "batches": batches,
    }))
}

/// The account's gacha history as the website's importer takes it.
pub async fn read_history(
    save: &GameSave,
    session: &Session,
    region: Region,
    proxy: Option<&Proxy>,
) -> Result<(String, String), GameError> {
    let key = history_key(save).ok_or(GameError("history_missing_session"))?;
    let response = read_player_data_in(session, region, proxy).await?;
    require_save_profile(player_data(&response)?, save)?;
    let (bytes, version) = authenticated(session, region, "app.gacha.GachaService/History", proxy).await?;
    let portable = sha(&format!("{}:{key}", region.id()));
    let snapshot = decode_history(&bytes, region.id(), &version, Some(&portable))?;
    Ok((format!("{key}.json"), snapshot.to_string()))
}

const PLAYER_COLLECTIONS: &[(u64, &str, &[(u64, &str)])] = &[
    (2, "_memberCards", &[(2, "_masterId"), (3, "_exp"), (4, "_awakeCount"), (5, "_rank"), (7, "_liveSkillLevel"), (8, "_performanceSkillLevel")]),
    (3, "_supportCards", &[(2, "_masterId"), (3, "_exp"), (5, "_rank"), (7, "_duplicateCount")]),
    (8, "_bandItems", &[(1, "_masterId"), (2, "_level")]),
    (12, "_characters", &[(1, "_masterId"), (2, "_exp")]),
    (13, "_characterFriendships", &[(1, "_masterId"), (2, "_exp")]),
];

fn player_data(response: &[u8]) -> Result<&[u8], FormatError> {
    if response.len() > RESPONSE_LIMIT {
        return Err(FormatError("player_data_size"));
    }
    let mut player = None;
    let mut reader = Reader::new(response);
    while let Some((number, field)) = reader.next()? {
        if let (1, Field::Bytes(value)) = (number, field) {
            if player.replace(value).is_some() {
                return Err(FormatError("player_data_missing"));
            }
        }
    }
    player.ok_or(FormatError("player_data_missing"))
}

fn tgw_points(player: &[u8]) -> Result<Option<u32>, FormatError> {
    let mut points = None;
    let mut reader = Reader::new(player);
    while let Some((number, field)) = reader.next()? {
        if number != 50 {
            continue;
        }
        let Field::Bytes(vip) = field else { return Err(FormatError("player_data_vip")); };
        // An observed Vip message may omit the proto3 default of zero points.
        let value = scalars(vip, &[1])?.get(&1).copied().unwrap_or(0);
        if value > i32::MAX as u64 || points.replace(value as u32).is_some() {
            return Err(FormatError("player_data_vip"));
        }
    }
    Ok(points)
}

async fn read_player_data_in(session: &Session, region: Region, proxy: Option<&Proxy>) -> Result<Vec<u8>, GameError> {
    let (bytes, _) = authenticated(session, region, "app.player.PlayerService/GetPlayerData", proxy).await?;
    Ok(bytes)
}

fn require_save_profile(player: &[u8], save: &GameSave) -> Result<(), GameError> {
    let mut reader = Reader::new(player);
    while let Some((number, field)) = reader.next()? {
        let (34, Field::Bytes(profile)) = (number, field) else { continue };
        let mut reader = Reader::new(profile);
        while let Some((number, field)) = reader.next()? {
            let (6, Field::Varint(id)) = (number, field) else { continue };
            return if id.to_string() == save.profile_id { Ok(()) } else { Err(GameError("history_account_mismatch")) };
        }
    }
    Err(GameError("player_data_unrecognized"))
}

pub async fn read_tgw_points(
    save: &GameSave,
    session: &Session,
    region: Region,
    proxy: Option<&Proxy>,
) -> Result<Option<u32>, GameError> {
    let response = read_player_data_in(session, region, proxy).await?;
    let player = player_data(&response)?;
    require_save_profile(player, save)?;
    Ok(tgw_points(player)?)
}

const TGW_POINTS_KEY: &str = "haneokaTgwPoints";

pub fn saved_tgw_points(save: &GameSave) -> Option<u32> {
    let points = save.documents.get(&DocumentKind::Cache)?.data.get(TGW_POINTS_KEY)?.as_u64()?;
    u32::try_from(points).ok()
}

/// The progress in a GetPlayerDataResponse, keyed as LocalCacheData's `_player`.
pub fn decode_player_data(response: &[u8]) -> Result<Map<String, Value>, FormatError> {
    decode_player(player_data(response)?)
}

fn decode_player(player: &[u8]) -> Result<Map<String, Value>, FormatError> {
    let mut out: Map<String, Value> = PLAYER_COLLECTIONS.iter().map(|(_, key, _)| ((*key).to_owned(), json!([]))).collect();
    out.insert("_items".into(), json!([]));
    let mut scores: std::collections::BTreeMap<i64, Map<String, Value>> = std::collections::BTreeMap::new();
    let mut records = 0;
    let (mut player_exp, mut profile_exp) = (None, None);
    let mut reader = Reader::new(player);
    while let Some((number, field)) = reader.next()? {
        if number == 9 {
            if let Field::Varint(exp) = field {
                player_exp = i32::try_from(exp).ok();
            }
            continue;
        }
        let Field::Bytes(value) = field else { continue };
        if number == 1 {
            records += 1;
            if records > 10000 {
                return Err(FormatError("player_data_size"));
            }
            let mut item = Reader::new(value);
            let (mut master, mut amount) = (0u64, 0u64);
            while let Some((field, value)) = item.next()? {
                match (field, value) {
                    (1, Field::Varint(v)) => master = v,
                    (2, Field::Varint(v)) => amount = v,
                    _ => {}
                }
            }
            if master == 0 || amount > i64::MAX as u64 {
                return Err(FormatError("player_data_item"));
            }
            let id = json!(master as i64);
            out["_items"].as_array_mut().unwrap().push(json!({
                "_masterId": id, "_count": amount as i64, "_masterItemId": id, "_amount": amount as i64,
            }));
            continue;
        }
        if number == 10 {
            records += 1;
            if records > 10000 {
                return Err(FormatError("player_data_size"));
            }
            let mut score = Reader::new(value);
            let (mut high, mut status, mut music, mut difficulty, mut mode) = (0u64, 0u64, 0u64, 0u64, 0u64);
            while let Some((field, value)) = score.next()? {
                match (field, value) {
                    (1, Field::Varint(v)) => high = v,
                    (2, Field::Varint(v)) => status = v,
                    (3, Field::Varint(v)) => music = v,
                    (4, Field::Varint(v)) => difficulty = v,
                    (5, Field::Varint(v)) => mode = v,
                    _ => {}
                }
            }
            if mode != 1 || !(1..=4).contains(&difficulty) || music == 0 {
                continue;
            }
            let cleared = match status {
                2 | 3 => 10,
                4 => 20,
                5 => 30,
                _ => 0,
            };
            let name = ["easy", "normal", "hard", "expert"][difficulty as usize - 1];
            let row = scores.entry(music as i64).or_insert_with(|| {
                let mut row = Map::new();
                row.insert("_masterMusicId".into(), json!(music as i64));
                row
            });
            let cleared_key = format!("_{name}ClearedStatus");
            if cleared > row.get(&cleared_key).and_then(Value::as_u64).unwrap_or(0) {
                row.insert(cleared_key, json!(cleared));
            }
            let high_key = format!("_{name}HighScore");
            if high > row.get(&high_key).and_then(Value::as_u64).unwrap_or(0) {
                row.insert(high_key, json!(high));
            }
            continue;
        }
        if number == 34 {
            let mut profile = Reader::new(value);
            let (mut profile_id, mut text_id, mut name, mut favorite) = (0u64, String::new(), String::new(), 0u64);
            while let Some((field, value)) = profile.next()? {
                match (field, value) {
                    (1, Field::Bytes(v)) => text_id = String::from_utf8_lossy(v).into_owned(),
                    (2, Field::Bytes(v)) => name = String::from_utf8_lossy(v).into_owned(),
                    (3, Field::Varint(v)) => profile_exp = i32::try_from(v).ok(),
                    (6, Field::Varint(v)) => profile_id = v,
                    (7, Field::Varint(v)) => favorite = v,
                    _ => {}
                }
            }
            let id = if profile_id > 0 { profile_id.to_string() } else { text_id };
            if !id.is_empty() {
                out.insert("_profileId".into(), json!(id));
            }
            if !name.is_empty() {
                out.insert("_name".into(), json!(name));
            }

            out.insert("_favoriteMemberCardId".into(), json!(favorite as i64));
            continue;
        }
        if number == 50 {
            let mut vip = Reader::new(value);
            let mut rank = 0u64;
            while let Some((field, value)) = vip.next()? {
                if let (7, Field::Varint(v)) = (field, value) {
                    rank = v;
                }
            }
            if rank > 0 {
                out.insert("_vip".into(), json!({ "_rank": rank as i64 }));
            }
            continue;
        }
        let Some((_, key, spec)) = PLAYER_COLLECTIONS.iter().find(|(n, _, _)| *n == number) else { continue };
        records += 1;
        if records > 10000 {
            return Err(FormatError("player_data_size"));
        }
        let mut row: Map<String, Value> = spec.iter().map(|(_, name)| ((*name).to_owned(), json!(0))).collect();
        let mut inner = Reader::new(value);
        while let Some((field_number, field)) = inner.next()? {
            if let (Some((_, name)), Field::Varint(v)) = (spec.iter().find(|(n, _)| *n == field_number), field) {
                row.insert((*name).to_owned(), json!(v as i64));
            }
        }
        if row.get("_masterId").and_then(Value::as_i64).unwrap_or(0) <= 0 {
            return Err(FormatError("player_data_identity"));
        }
        out.get_mut(*key).unwrap().as_array_mut().unwrap().push(Value::Object(row));
    }
    if let Some(exp) = player_exp.or(profile_exp) {
        out.insert("_exp".into(), json!(exp));
    }
    out.insert("_liveMusicResults".into(), Value::Array(scores.into_values().map(Value::Object).collect()));
    // An omitted friendship list does not replace progress in the local save.
    if out["_characterFriendships"].as_array().is_some_and(Vec::is_empty) {
        out.remove("_characterFriendships");
    }
    Ok(out)
}

fn ids(rows: Option<&Value>) -> std::collections::HashSet<String> {
    rows.and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(|r| r.get("_masterId")).map(|v| v.to_string().trim_matches('"').to_owned()).collect())
        .unwrap_or_default()
}

/// GetPlayerDataResponse.playerData (1) → PlayerData.playerMissionData (24)
/// → PlayerMissionData.missionCounters (1).
pub async fn read_mission_counters(
    save: &GameSave,
    session: &Session,
    region: Region,
    proxy: Option<&Proxy>,
) -> Result<Vec<Value>, GameError> {
    let bytes = read_player_data_in(session, region, proxy).await?;
    require_save_profile(player_data(&bytes)?, save)?;
    let mut counters = Vec::new();
    let mut response = Reader::new(&bytes);
    while let Some((field, value)) = response.next()? {
        let (1, Field::Bytes(player)) = (field, value) else { continue };
        let mut player = Reader::new(player);
        while let Some((field, value)) = player.next()? {
            let (24, Field::Bytes(missions)) = (field, value) else { continue };
            let mut missions = Reader::new(missions);
            while let Some((field, value)) = missions.next()? {
                let (1, Field::Bytes(counter)) = (field, value) else { continue };
                let mut values = [0; 4];
                let mut counter = Reader::new(counter);
                while let Some((field, value)) = counter.next()? {
                    if let (1..=4, Field::Varint(value)) = (field, value) {
                        values[field as usize - 1] = value;
                    }
                }
                let [kind, song, difficulty, count] = values;
                if matches!(kind, 76 | 77 | 78 | 81 | 102 | 108 | 137 | 144 | 145 | 146)
                    && count <= i64::MAX as u64
                {
                    counters.push(json!({ "missionType": kind, "param1": song, "param2": difficulty, "progress": count.to_string() }));
                }
            }
        }
    }
    Ok(counters)
}

/// The save with its card, character, friendship and band item lists updated from the
/// game server's current ones. A response missing cards the save already has
/// is refused: cards are never lost in the game.
pub async fn refresh(
    save: &GameSave,
    session: &Session,
    region: Region,
    proxy: Option<&Proxy>,
) -> Result<GameSave, GameError> {
    let response = read_player_data_in(session, region, proxy).await?;
    let observed = player_data(&response)?;
    require_save_profile(observed, save)?;
    let fresh = decode_player(observed)?;
    let player = save.player().cloned().unwrap_or_default();
    for key in ["_memberCards", "_supportCards"] {
        let known = ids(player.get(key));
        if !known.is_empty() && !known.is_subset(&ids(fresh.get(key))) {
            return Err(GameError("player_data_unrecognized"));
        }
    }
    if fresh.get("_memberCards").and_then(Value::as_array).is_none_or(Vec::is_empty) {
        return Err(GameError("player_data_unrecognized"));
    }
    let mut updated = save.clone();
    let mut cache = save.documents.get(&DocumentKind::Cache).map(|d| d.data.clone()).unwrap_or_default();
    let mut next = player;
    if fresh.get("_exp").is_some_and(|exp| next.get("_exp") != Some(exp)) {
        for field in ["_playerRankUpData", "_playerRank", "_rank"] { next.remove(field); }
    }
    for (key, value) in fresh {
        next.insert(key, value);
    }
    if updated.name.is_none() {
        updated.name = next.get("_name").and_then(Value::as_str).map(str::to_owned);
    }
    cache.insert("_player".into(), Value::Object(next));
    if let Ok(Some(points)) = tgw_points(observed) {
        cache.insert(TGW_POINTS_KEY.into(), json!(points));
    } else {
        cache.remove(TGW_POINTS_KEY);
    }
    updated.documents.insert(
        DocumentKind::Cache,
        SaveDocument { kind: DocumentKind::Cache, data: cache, modified_at: Some(chrono::Utc::now()) },
    );
    Ok(updated)
}

/// Imports an account whose session came from a device log. The game's
/// session player ID is not the in-game profile ID, so the server profile is
/// read first; the region is that of the server that accepts the session.
pub async fn import_account(
    log: &crate::device_log::GameLogSession,
    release: GameRelease,
    source: String,
    proxy: Option<&Proxy>,
) -> Result<GameSave, GameError> {
    let session = Session::from_log(log);
    let candidates: Vec<Region> = if release == GameRelease::Jp {
        vec![Region::Jp]
    } else {
        vec![Region::Hmt, Region::En, Region::Ko, Region::Jp]
    };
    let mut last = GameError("game_log_region");
    for region in candidates {
        let response = match read_player_data_in(&session, region, proxy).await {
            Ok(bytes) => bytes,
            Err(error) => {
                last = error;
                continue;
            }
        };
        let observed = player_data(&response)?;
        let fresh = decode_player(observed)?;
        let profile_id = fresh.get("_profileId").and_then(Value::as_str).filter(|id| !id.is_empty())
            .ok_or(GameError("player_data_unrecognized"))?.to_owned();
        let actual_release = if region == Region::Jp { GameRelease::Jp } else { release };
        let points = tgw_points(observed).ok().flatten();
        let name = fresh.get("_name").and_then(Value::as_str).map(str::to_owned);
        let mut cache = Map::new();
        cache.insert("_player".into(), Value::Object(fresh));
        if let Some(points) = points {
            cache.insert(TGW_POINTS_KEY.into(), json!(points));
        }
        let mut documents = std::collections::BTreeMap::new();
        documents.insert(
            DocumentKind::Cache,
            SaveDocument { kind: DocumentKind::Cache, data: cache, modified_at: Some(chrono::Utc::now()) },
        );
        return Ok(GameSave {
            profile_id,
            name,
            release: Some(actual_release),
            source,
            documents,
        });
    }
    Err(last)
}

/// The current client version discovered from the region's public version API.
pub async fn client_version(region: Region, proxy: Option<&Proxy>) -> Result<String, GameError> {
    discover(region, cfg!(target_os = "ios"), proxy, None).await
}
