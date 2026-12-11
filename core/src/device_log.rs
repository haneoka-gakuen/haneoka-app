//! Reads the newest player session from the game's `DeviceLogs` files.
//!
//! The game writes each request's headers to its daily log; the last block
//! with a player ID and credential is the session the game is using now.

use std::collections::HashMap;

use serde_json::Value;

#[derive(Clone, PartialEq, Eq)]
pub struct GameLogSession {
    pub player_id: String,
    pub credential: String,
    pub client_version: String,
    pub bid: Option<String>,
    pub device_id: Option<String>,
    pub ios: Option<bool>,
    pub master_version: Option<String>,
    pub resource_version: Option<String>,
}

pub(crate) fn daily_log_date(path: &str) -> Option<chrono::NaiveDate> {
    let mut parts = path.rsplit(['/', '\\']);
    let name = parts.next()?;
    if !parts.next()?.eq_ignore_ascii_case("DeviceLogs") || !name.get(8..)?.eq_ignore_ascii_case(".log") {
        return None;
    }
    chrono::NaiveDate::parse_from_str(name.get(..8)?, "%Y%m%d").ok()
}

fn text(value: Option<&Value>, maximum: usize) -> Option<String> {
    let value = value?.as_str()?;
    (!value.is_empty()
        && value.len() <= maximum
        && !value.chars().any(|c| c.is_control() || c == ' '))
    .then(|| value.to_owned())
}

fn version(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    (2..=5).contains(&parts.len())
        && parts.iter().all(|part| !part.is_empty() && part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit()))
}

fn player_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The last complete request block with a player identity and credential.
pub fn latest(log: &str) -> Option<GameLogSession> {
    latest_for_player(log, None)
}

/// Restricts the search to the selected account when its game player ID is known.
pub fn latest_for_player(log: &str, player_id: Option<&str>) -> Option<GameLogSession> {
    sessions(log).into_iter().rfind(|session| player_id.is_none_or(|id| session.player_id == id))
}

/// Collects the newest complete block for each account appearing in a log.
pub(crate) fn sessions(log: &str) -> Vec<GameLogSession> {
    let mut found = HashMap::<String, (usize, GameLogSession)>::new();
    for (position, line) in log.lines().enumerate() {
        let Some(raw) = line.trim().strip_prefix("h=") else { continue };
        let Ok(Value::Object(values)) = serde_json::from_str::<Value>(raw) else { continue };
        let Some(id) = text(values.get("x-player-id"), 128).filter(|id| player_id(id)) else { continue };
        let Some(credential) = text(values.get("x-player-credential"), 512) else { continue };
        let Some(client_version) = text(values.get("x-client-version"), 32).filter(|v| version(v)) else { continue };
        let bid = text(values.get("x-player-bid"), 64);
        let master = text(values.get("x-master-version"), 128);
        let resource = text(values.get("x-resource-version"), 128);
        let device_id = text(values.get("x-device-id"), 128);
        let ios = match values.get("x-platform").and_then(Value::as_str) {
            Some(value) if value.eq_ignore_ascii_case("ios") => Some(true),
            Some(value) if value.eq_ignore_ascii_case("android") => Some(false),
            _ => None,
        };
        let previous = found.remove(&id).map(|(_, row)| row);
        found.insert(id.clone(), (position, GameLogSession {
            player_id: id,
            credential,
            client_version,
            bid: bid.or_else(|| previous.as_ref().and_then(|row| row.bid.clone())),
            device_id: device_id.or_else(|| previous.as_ref().and_then(|row| row.device_id.clone())),
            ios: ios.or_else(|| previous.as_ref().and_then(|row| row.ios)),
            master_version: master.or_else(|| previous.as_ref().and_then(|row| row.master_version.clone())),
            resource_version: resource.or_else(|| previous.and_then(|row| row.resource_version)),
        }));
    }
    let mut sessions: Vec<_> = found.into_values().collect();
    sessions.sort_unstable_by_key(|(position, _)| *position);
    sessions.into_iter().map(|(_, session)| session).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_complete_session() {
        let log = r#"
2026-12-09T17:59:19.124+09:00 [I] [API] SEND /app.playerlogin.PlayerLoginService/GetServerList
  h={ "x-player-id": "p-1", "x-player-credential": "old-key-123", "x-override-device-id": "1", "x-client-version": "1.3.1", "x-player-bid": "42" }
2026-12-09T20:40:01.802+09:00 [I] [API] SEND /app.player.PlayerService/GetPlayerData
  h={ "x-player-id": "p-1", "x-player-credential": "new-key-456", "x-request-id": "r", "x-client-version": "1.3.1", "x-player-bid": "42", "x-master-version": "abc", "x-resource-version": "1.3.0.100" }
"#;
        let session = latest(log).expect("session");
        assert_eq!(session.player_id, "p-1");
        assert_eq!(session.credential, "new-key-456");
        assert_eq!(session.client_version, "1.3.1");
        assert_eq!(session.bid.as_deref(), Some("42"));
        assert_eq!(session.master_version.as_deref(), Some("abc"));
        assert_eq!(session.resource_version.as_deref(), Some("1.3.0.100"));
    }

    #[test]
    fn ignores_incomplete_or_foreign_lines() {
        let log = r#"
  h={ "x-player-id": "p-1" }
  h={ "x-player-id": "p-1", "x-player-credential": "key", "x-client-version": "nope" }
  body={ "x-player-id": "p-1", "x-player-credential": "key", "x-client-version": "1.3.1" }
"#;
        assert!(latest(log).is_none());
    }
}
