//! Reads the newest player session from the game's `DeviceLogs` files.
//!
//! The game writes each request's headers to its daily log; the last block
//! with a player ID and credential is the session the game is using now.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameLogSession {
    pub player_id: String,
    pub credential: String,
    pub client_version: String,
    pub bid: Option<String>,
    pub master_version: Option<String>,
    pub resource_version: Option<String>,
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
    let mut found: Option<GameLogSession> = None;
    for line in log.lines() {
        let Some(raw) = line.trim().strip_prefix("h=") else { continue };
        let Ok(Value::Object(values)) = serde_json::from_str::<Value>(raw) else { continue };
        let Some(id) = text(values.get("x-player-id"), 128).filter(|id| player_id(id)) else { continue };
        let Some(credential) = text(values.get("x-player-credential"), 512) else { continue };
        let Some(client_version) = text(values.get("x-client-version"), 32).filter(|v| version(v)) else { continue };
        let bid = text(values.get("x-player-bid"), 64);
        let master = text(values.get("x-master-version"), 128);
        let resource = text(values.get("x-resource-version"), 128);
        if let Some(previous) = found.as_mut().filter(|previous| previous.player_id == id) {
            previous.credential = credential;
            previous.client_version = client_version;
            previous.bid = bid.or(previous.bid.take());
            previous.master_version = master.or(previous.master_version.take());
            previous.resource_version = resource.or(previous.resource_version.take());
        } else {
            found = Some(GameLogSession {
                player_id: id,
                credential,
                client_version,
                bid,
                master_version: master,
                resource_version: resource,
            });
        }
    }
    found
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
