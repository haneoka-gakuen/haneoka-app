//! `window.haneokaApp.call(method, args)`: the website's app methods
//! (src/lib/app-bridge.ts in the website).

use base64::Engine;
use haneoka_core::save::{GameRelease, GameSave, SaveCollector};
use haneoka_core::{device_log, export, game};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tauri_plugin_fs::FsExt;
use tauri_plugin_haneoka_device::DeviceExt;

use crate::{platform, sign_in, AppState};

type Result<T> = std::result::Result<T, String>;

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn state(app: &AppHandle) -> tauri::State<'_, AppState> {
    app.state::<AppState>()
}

/// The page's account lists follow the store.
fn accounts_changed(window: &WebviewWindow) {
    let _ = window.eval("dispatchEvent(new Event('haneoka-app-accounts'))");
}

/// The save a request names, or the only one on [server]. Several saves and
/// no key: the page asks the reader to choose (`choose_account`).
fn choose(app: &AppHandle, args: &Value, matches: impl Fn(&GameSave) -> bool) -> Result<Option<GameSave>> {
    let saves = state(app).accounts.saves();
    if let Some(key) = text(args, "key") {
        return Ok(saves.into_iter().find(|s| s.key() == key));
    }
    let mut candidates: Vec<GameSave> = saves.into_iter().filter(|s| matches(s)).collect();
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.pop()),
        _ => Err("choose_account".into()),
    }
}

fn store(app: &AppHandle, saves: Vec<GameSave>) -> Result<Vec<String>> {
    let accounts = &state(app).accounts;
    saves
        .into_iter()
        .map(|save| accounts.put(save).map(|s| s.key()).map_err(|e| e.to_string()))
        .collect()
}

fn queue_imports(app: &AppHandle, window: &WebviewWindow, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    crate::save_import::enqueue(&state(app), keys)?;
    let jobs: Vec<_> = crate::save_import::jobs(&state(app))
        .into_iter().filter(|job| keys.contains(&job.key)).collect();
    let uploader = app.clone();
    let uploads = jobs.clone();
    tauri::async_runtime::spawn(async move {
        for job in uploads.iter().filter(|job| job.actions.iter().any(|action| action == "save")) {
            if let Err(error) = upload_imported_save(&uploader, job).await {
                log::debug!("private save remains queued: {error}");
            }
        }
    });
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        for job in &jobs {
            for action in job.actions.iter().filter(|action| matches!(action.as_str(), "team" | "songs" | "history")) {
                let _ = prepare_save_import(&app, &job.id, action).await;
            }
        }
    });
    accounts_changed(window);
    Ok(())
}

fn imported(app: &AppHandle, window: &WebviewWindow, mut collector: SaveCollector) -> Result<Value> {
    let unreadable = collector.unreadable;
    let logs = collector.take_device_logs();
    let keys = store(app, collector.saves())?;
    if let Some(latest) = logs.last() {
        let state = state(app);
        *state.log_session.lock().unwrap() = Some(game::Session::from_log(latest));
        let mut imported = state.imported_log_sessions.lock().unwrap();
        imported.extend(logs.iter().map(|log| (log.player_id.clone(), game::Session::from_log(log))));
    }
    queue_imports(app, window, &keys)?;
    Ok(json!({ "keys": keys, "unreadable": unreadable }))
}

async fn read_picked(app: &AppHandle, path: FilePath) -> Option<(Vec<u8>, String)> {
    let name = path.to_string();
    let bytes = match path {
        FilePath::Path(path) => tokio::fs::read(path).await.ok()?,
        url => app.fs().read(url).ok()?,
    };
    Some((bytes, name))
}

async fn pick_files(app: &AppHandle) -> Option<Vec<FilePath>> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_files(move |files| {
        let _ = sender.send(files);
    });
    receiver.await.ok().flatten()
}

#[cfg(desktop)]
async fn pick_folder(app: &AppHandle) -> Option<std::path::PathBuf> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |folder| {
        let _ = sender.send(folder.and_then(|f| f.into_path().ok()));
    });
    receiver.await.ok().flatten()
}

async fn save_file(app: &AppHandle, name: &str, bytes: Vec<u8>) -> Result<bool> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.dialog().file().set_file_name(name).save_file(move |path| {
        let _ = sender.send(path);
    });
    let Some(path) = receiver.await.ok().flatten() else { return Ok(false) };
    match path {
        FilePath::Path(path) => tokio::fs::write(path, bytes).await.map_err(|e| e.to_string())?,
        url => {
            use std::io::Write;
            let mut options = tauri_plugin_fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            let mut file = app.fs().open(url, options).map_err(|e| e.to_string())?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
        }
    }
    Ok(true)
}

fn log_in_folder(path: &std::path::Path) -> Option<device_log::GameLogSession> {
    let mut root = Some(path);
    for _ in 0..4 {
        let directory = root?;
        let logs = directory.join("DeviceLogs");
        if logs.is_dir() {
            let mut names: Vec<_> = std::fs::read_dir(&logs).into_iter().flatten().filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .filter(|entry| entry.metadata().is_ok_and(|meta| meta.len() <= haneoka_core::codec::MAX_FILE_BYTES as u64))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.get(..8).is_some_and(|date| date.bytes().all(|byte| byte.is_ascii_digit()))
                    && name.get(8..) == Some(".log")).collect();
            names.sort_unstable();
            for name in names.into_iter().rev().take(3) {
                if let Ok(text) = std::fs::read_to_string(logs.join(name)) {
                    if let Some(log) = device_log::latest(&text) {
                        return Some(log);
                    }
                }
            }
        }
        root = directory.parent();
    }
    None
}

/// The newest game log from a phone, a chosen file, or the platform's own source.
async fn read_game_log(
    app: &AppHandle, source: Option<&str>, server: Option<&str>, player_id: Option<&str>,
) -> Result<Option<(String, String, String)>> {
    let pick = async || {
        let Some(files) = pick_files(app).await else { return Ok(None) };
        let mut files: Vec<_> = files.into_iter().map(|file| {
            let path = file.to_string();
            let name = path.rsplit(['/', '\\']).next().unwrap_or("");
            let date = name.get(..8).filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
                .unwrap_or("").to_owned();
            (date, path, file)
        }).collect();
        files.sort_by(|a, b| (&b.0, &b.1).cmp(&(&a.0, &a.1)));
        for (_, _, file) in files {
            let Some((bytes, name)) = read_picked(app, file).await else { continue };
            if bytes.len() > haneoka_core::codec::MAX_FILE_BYTES { continue; }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if device_log::latest_for_player(&text, player_id).is_some() {
                return Ok(Some((text, name, String::new())));
            }
        }
        Err("game_log_no_session".into())
    };
    if source == Some("files") {
        return pick().await;
    }
    #[cfg(desktop)]
    if source != Some("shizuku") {
        let mut failure = None;
        if let Ok(adb) = adb(app) {
            let devices = adb.devices().await.map_err(|error| error.0)?;
            for device in devices.into_iter().filter(|device| device.state == "device") {
                match adb.latest_log(&device.serial, server, player_id).await {
                    Ok(Some(log)) => return Ok(Some((log.text, log.name, log.release.package_id().to_owned()))),
                    Ok(None) => {}
                    Err(error) => failure = Some(error.0),
                }
            }
        } else if source == Some("adb") {
            return Err("adb_missing".into());
        }
        if source == Some("adb") {
            return failure.map_or(Ok(None), Err);
        }
    }
    #[cfg(target_os = "android")]
    if source != Some("adb") {
        let mut failure = None;
        for release in GameRelease::ALL.into_iter().filter(|release| server.is_none_or(|id| release.server() == id)) {
            let mut before = None;
            for _ in 0..3 {
                let value = match app.device().shizuku_read_log(release.package_id(), before.as_deref()).await {
                    Ok(value) => value,
                    Err(error) => { failure = Some(error); break; }
                };
                let Some(name) = value["name"].as_str() else { break };
                if let Some(text) = value["text"].as_str().filter(|text| device_log::latest_for_player(text, player_id).is_some()) {
                    return Ok(Some((text.to_owned(), name.to_owned(), release.package_id().to_owned())));
                }
                before = Some(name.to_owned());
            }
        }
        if source == Some("shizuku") {
            return failure.map_or(Ok(None), Err);
        }
    }
    if source.is_none() {
        return pick().await;
    }
    let _ = (app, source, server);
    Ok(None)
}

fn remember_session(app: &AppHandle, key: String, session: game::Session) {
    state(app).verified_log_sessions.lock().unwrap().insert(key, session);
}

async fn session_for_save(app: &AppHandle, save: &GameSave, tried: &[game::Session]) -> Result<game::Session> {
    let state = state(app);
    let verified = state.verified_log_sessions.lock().unwrap().get(&save.key()).cloned();
    let player_id = verified.as_ref().map(game::Session::player_id).or_else(|| save.session_player_id());
    let imported = player_id.and_then(|id| state.imported_log_sessions.lock().unwrap().get(id).cloned());
    let cached = state.log_session.lock().unwrap().clone()
        .filter(|session| Some(session.player_id()) == player_id);
    let untried = |session: &game::Session| !tried.contains(session);
    if let Some(session) = [verified.clone(), imported, cached, game::Session::from_save(save)]
        .into_iter().flatten().find(untried)
    {
        return Ok(session);
    }
    let source = if cfg!(desktop) { "adb" } else { "shizuku" };
    let (text, _, _) = read_game_log(app, Some(source), save.server(), player_id).await?.ok_or("game_log_empty")?;
    let log = device_log::latest_for_player(&text, player_id).ok_or("game_log_no_session")?;
    let session = game::Session::from_log(&log);
    if untried(&session) { Ok(session) } else { Err("history_missing_session".into()) }
}

/// All account reads validate the returned profile before remembering a session.
async fn read_account<T, F>(app: &AppHandle, save: &GameSave, read: impl Fn(game::Session) -> F) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, game::GameError>>,
{
    let mut tried = Vec::new();
    let mut last = None;
    for _ in 0..3 {
        let session = session_for_save(app, save, &tried).await.map_err(|error| last.clone().unwrap_or(error))?;
        match read(session.clone()).await {
            Ok(value) => {
                remember_session(app, save.key(), session);
                return Ok(value);
            }
            Err(error) if matches!(error.0, "history_session_expired" | "history_account_mismatch") => {
                last = Some(error.0.to_owned());
                tried.push(session);
            }
            Err(error) => return Err(error.0.to_owned()),
        }
    }
    Err(last.unwrap_or_else(|| "history_missing_session".into()))
}

async fn read_history_for(app: &AppHandle, save: &GameSave) -> Result<(String, String)> {
    let region = game::Region::of(save).ok_or("history_missing_session")?;
    let proxy = platform::game_proxy();
    let proxy = proxy.as_ref();
    read_account(app, save, |session| async move { game::read_history(save, &session, region, proxy).await }).await
}

async fn refresh_game_save(app: &AppHandle, save: &GameSave) -> Result<GameSave> {
    let region = game::Region::of(save).ok_or("history_missing_session")?;
    let proxy = platform::game_proxy();
    let proxy = proxy.as_ref();
    read_account(app, save, |session| async move { game::refresh(save, &session, region, proxy).await }).await
}

fn release_arg(args: &Value) -> Option<GameRelease> {
    text(args, "release").and_then(|r| GameRelease::from_package(r).or_else(|| GameRelease::from_name(r)))
}

#[cfg(desktop)]
fn adb(app: &AppHandle) -> Result<haneoka_core::adb::Adb> {
    let bundled = state(app).resources.as_ref().map(|r| r.join("tools").join("adb"));
    haneoka_core::adb::locate(bundled.as_deref()).map(haneoka_core::adb::Adb::new).ok_or_else(|| "adb_missing".to_owned())
}

/// An unavailable game session still leaves the stored team snapshot usable.
async fn refreshed(app: &AppHandle, save: GameSave) -> GameSave {
    match refresh_game_save(app, &save).await {
        Ok(updated) => state(app).accounts.put(updated).unwrap_or(save),
        Err(_) => save,
    }
}

fn box_import(save: &GameSave, points: Option<u32>) -> Value {
    let points = points.or_else(|| game::saved_tgw_points(save));
    json!({ "server": save.server(), "key": save.key(), "text": export::team_package(save), "tgwPoints": points })
}

/// The reader's site session, as the web view holds it.
async fn site_session(app: &AppHandle, origin: &str) -> Option<String> {
    // Android reads the web view's cookie store through the device plugin.
    #[cfg(target_os = "android")]
    let header = {
        let value: Value = app.device().call("siteCookies", json!({ "url": origin })).await.ok()?;
        value["cookie"].as_str().unwrap_or_default().to_owned()
    };
    #[cfg(not(target_os = "android"))]
    let header = {
        let window = app.get_webview_window("main")?;
        let url = url::Url::parse(origin).ok()?;
        let cookies = tauri::async_runtime::spawn_blocking(move || window.cookies_for_url(url)).await.ok()?.ok()?;
        cookies.iter().map(|cookie| format!("{}={}", cookie.name(), cookie.value())).collect::<Vec<_>>().join("; ")
    };
    (!header.is_empty()).then_some(header)
}

/// Sync the private snapshot while the reader is still on the App's own import or save page.
async fn upload_imported_save(app: &AppHandle, job: &crate::save_import::Job) -> Result<()> {
    let Some(owner) = job.owner.as_deref() else { return Ok(()) };
    let state = state(app);
    if crate::save_import::options(&state)["save"] != true
        || state.preference("saveImportOwner").as_str() != Some(owner)
    {
        return Ok(());
    }
    let Some(save) = state.accounts.find(&job.key) else { return Ok(()) };
    if save.server() != Some(job.server.as_str())
        || save.modified_at().map(|date| date.timestamp_millis()) != job.saved_at
        || haneoka_core::save::region_of_profile(&save.profile_id).is_none()
    {
        return Ok(());
    }
    let origin = crate::current_origin(app);
    let Some(cookie) = site_session(app, &origin).await else { return Ok(()) };
    if !crate::save_import::jobs(&state).iter().any(|current|
        current.id == job.id && current.actions.iter().any(|action| action == "save")) {
        return Ok(());
    }
    let identity = format!("private-save:{}:{}", job.server, save.profile_id);
    let digest = format!("{:x}", Sha256::digest(identity));
    let slot = &digest[..32];
    let snapshot: Value = serde_json::from_slice(&export::full(&save)).map_err(|error| error.to_string())?;
    let body = serde_json::to_vec(&json!({
        "snapshot": snapshot,
        "label": save.name.as_deref().unwrap_or(""),
        "profile": {
            "uid": save.profile_id, "name": save.name,
            "rank": save.player_rank(), "server": save.server(),
        },
    })).map_err(|error| error.to_string())?;
    if body.len() > 16 * 1024 * 1024 { return Err("save_too_large".into()); }
    let headers = [
        ("Cookie", cookie.as_str()), ("Origin", origin.as_str()),
        ("X-Haneoka-Expected-User", owner), ("Content-Type", "application/json"),
    ];
    let (status, content) = haneoka_core::http::request("PUT", &format!("{origin}/api/v1/account/private-game-saves/{slot}"),
        &headers, Some(&body), 64 * 1024).await.map_err(|error| error.0.to_owned())?;
    if !(200..300).contains(&status) { return Err("save_cloud_unavailable".into()); }
    let result: Value = serde_json::from_slice(&content).map_err(|error| error.to_string())?;
    if result["save"]["id"].as_str() != Some(slot) { return Err("save_scope_changed".into()); }
    crate::save_import::complete(&state, &job.id, "save")
}

/// The linked-player list of the reader's Haneoka account; `None` when signed out.
async fn linked_players(app: &AppHandle, method: &str, path: &str, body: Option<Value>) -> Result<Option<Vec<Value>>> {
    linked_players_for_owner(app, method, path, body, None).await
}

async fn linked_players_for_owner(app: &AppHandle, method: &str, path: &str, body: Option<Value>, owner: Option<&str>) -> Result<Option<Vec<Value>>> {
    let origin = crate::current_origin(app);
    let Some(cookie) = site_session(app, &origin).await else { return Ok(None) };
    let payload = body.map(|value| value.to_string());
    let mut headers = vec![("Cookie", cookie.as_str()), ("Origin", origin.as_str())];
    if let Some(owner) = owner {
        headers.push(("X-Haneoka-Expected-User", owner));
    }
    if payload.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    let (status, response) = haneoka_core::http::request(method, &format!("{origin}{path}"), &headers, payload.as_deref().map(str::as_bytes), 1 << 20)
        .await
        .map_err(|e| e.0.to_owned())?;
    if status == 401 {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(&response).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(value["error"].as_str().unwrap_or("link_failed").to_owned());
    }
    Ok(Some(value["accounts"].as_array().cloned().unwrap_or_default()))
}

fn player_link(players: Option<Vec<Value>>, save: &GameSave) -> Value {
    let Some(players) = players else { return json!({ "signedIn": false }) };
    let link = players.into_iter().find(|row| {
        row["region"].as_str() == save.server() && row["playerUid"].as_str() == Some(save.profile_id.as_str())
    });
    json!({ "signedIn": true, "link": link })
}

async fn song_progress(app: &AppHandle, save: &GameSave) -> Value {
    let mut progress = export::song_progress(save);
    if progress["missionCounters"].as_array().is_some_and(Vec::is_empty) {
        let Some(region) = game::Region::of(save) else {
            progress["countError"] = json!("history_missing_session");
            return progress;
        };
        let proxy = platform::game_proxy();
        let proxy = proxy.as_ref();
        match read_account(app, save, |session| async move { game::read_mission_counters(save, &session, region, proxy).await }).await {
            Ok(counters) => progress["missionCounters"] = Value::Array(counters),
            Err(error) => progress["countError"] = json!(error),
        }
    }
    progress
}

async fn prepare_save_import(app: &AppHandle, id: &str, action: &str) -> Result<Value> {
    let state = state(app);
    let cache = matches!(action, "team" | "songs" | "history");
    let _reads = if cache { Some(state.save_import_reads.lock().await) } else { None };
    let jobs = crate::save_import::jobs(&state);
    let job = jobs.iter().find(|job| job.id == id && job.actions.iter().any(|value| value == action)).ok_or("save_import_obsolete")?;
    if crate::save_import::options(&state)[action] == false { return Ok(Value::Null); }
    let save = state.accounts.find(&job.key).ok_or("save_not_found")?;
    if job.saved_at.is_some_and(|expected| save.modified_at().map(|date| date.timestamp_millis()) != Some(expected)) {
        return Err("save_import_obsolete".to_owned());
    }
    if cache {
        if let Some(Ok(mut value)) = crate::save_import::prepared(&state, id, action) {
            if value["countError"].is_null() {
                if action == "songs" {
                    value["marks"] = Value::Object(export::song_marks(&save));
                }
                return Ok(value);
            }
        }
    }
    let server = save.server().filter(|server| *server == job.server.as_str()).ok_or("save_import_server")?;
    let result = match action {
        "team" => {
            let points = match (game::saved_tgw_points(&save), game::Region::of(&save)) {
                (None, Some(region)) => {
                    let proxy = platform::game_proxy();
                    let (save, proxy) = (&save, proxy.as_ref());
                    read_account(app, save, |session| async move { game::read_tgw_points(save, &session, region, proxy).await })
                        .await.ok().flatten()
                }
                (points, _) => points,
            };
            if state.accounts.find(&job.key).is_none_or(|current| current.modified_at() != save.modified_at()) {
                return Err("save_import_obsolete".to_owned());
            }
            Ok(box_import(&save, points))
        }
        "save" => Ok(json!({ "server": server, "key": save.key(), "name": save.name, "rank": save.player_rank(),
            "text": String::from_utf8(export::full(&save)).map_err(|error| error.to_string())? })),
        "songs" => Ok(song_progress(app, &save).await),
        "history" => {
            read_history_for(app, &save).await
                .map(|(name, text)| json!({ "files": [{ "name": name, "text": text }] }))
        }
        "link" => {
            if job.account_scoped && job.owner.is_none() {
                return Ok(Value::Null);
            }
            let owner = job.owner.as_deref();
            let Some(players) = linked_players_for_owner(app, "GET", "/api/v1/account/game-accounts", None, owner).await? else {
                return Ok(Value::Null);
            };
            let linked = player_link(Some(players), &save);
            let visibility = linked["link"]["visibility"].as_str().unwrap_or("private");
            let body = json!({
                "server": save.server(), "profileId": save.profile_id, "name": save.name,
                "visibility": visibility, "savedAt": save.modified_at().map(|time| time.timestamp_millis()),
                "summary": export::player_summary(&save),
            });
            Ok(player_link(linked_players_for_owner(app, "PUT", "/api/v1/account/game-accounts", Some(body), owner).await?, &save))
        }
        _ => Err("save_import_action".to_owned()),
    };
    if cache {
        if let Ok(value) = &result {
            if value["countError"].is_null() {
                crate::save_import::save_prepared(&state, id, action, &result);
            }
        }
    }
    result
}

async fn dispatch(app: &AppHandle, window: &WebviewWindow, method: &str, args: &Value) -> Result<Value> {
    let window = window.clone();
    match method {
        "saveImportOptions" => {
            let state = state(app);
            if args.is_object() && args.as_object().is_some_and(|args| !args.is_empty()) {
                crate::save_import::set_options(&state, args)
            } else {
                Ok(crate::save_import::options(&state))
            }
        }
        "saveImportJobs" => {
            let mut jobs = crate::save_import::jobs(&state(app));
            if args["accountScoped"] != true {
                for job in jobs.iter_mut().filter(|job| job.account_scoped) {
                    job.actions.retain(|action| !matches!(action.as_str(), "team" | "songs" | "save"));
                }
                jobs.retain(|job| !job.actions.is_empty());
            }
            Ok(json!(jobs))
        }
        "saveImportOwner" => {
            if crate::site_origin(&window.url().map_err(|error| error.to_string())?).is_none() {
                return Err("origin".into());
            }
            let owner = args["owner"].as_str().filter(|owner| !owner.is_empty() && owner.len() <= 128);
            state(app).set_preference("saveImportOwner", json!(owner));
            Ok(Value::Null)
        }
        "claimSaveImport" => {
            if crate::site_origin(&window.url().map_err(|error| error.to_string())?).is_none() {
                return Err("origin".into());
            }
            let owner = text(args, "owner").filter(|value| !value.is_empty() && value.len() <= 128).ok_or("owner")?;
            Ok(json!(crate::save_import::claim(&state(app), text(args, "id").ok_or("id")?, owner)?))
        }
        "completeSaveImport" => {
            crate::save_import::complete(&state(app), text(args, "id").ok_or("id")?, text(args, "action").ok_or("action")?)?;
            Ok(Value::Null)
        }
        "prepareSaveImport" => prepare_save_import(app, text(args, "id").ok_or("id")?, text(args, "action").ok_or("action")?).await,
        "checkAppUpdate" => {
            let origin = crate::current_origin(app);
            let locale = state(app).preference("locale");
            Ok(json!(crate::update::check_now(app, &origin, locale.as_str().unwrap_or("en")).await))
        }
        "gameAccounts" => Ok(Value::Array(state(app).accounts.saves().iter().map(export::account_entry).collect())),
        "saveSnapshot" => {
            let save = state(app).accounts.find(text(args, "key").unwrap_or_default()).ok_or("save_not_found")?;
            let snapshot = if args["complete"] == true {
                String::from_utf8(export::full(&save)).map_err(|error| error.to_string())?
            } else {
                export::snapshot(&save)
            };
            Ok(json!({ "text": snapshot, "tgwPoints": game::saved_tgw_points(&save) }))
        }
        "boxAccount" => {
            let server = text(args, "server");
            let Some(save) = choose(app, args, |s| server.is_none_or(|server| s.server() == Some(server)))? else {
                return Ok(Value::Null);
            };
            let save = refreshed(app, save).await;
            accounts_changed(&window);
            Ok(box_import(&save, None))
        }
        "songProgress" => {
            let server = text(args, "server");
            let save = choose(app, args, |s| server.is_none_or(|server| s.server() == Some(server)))?;
            let Some(save) = save else { return Ok(Value::Null) };
            Ok(song_progress(app, &save).await)
        }
        "gachaHistory" => {
            let history = text(args, "key");
            let saves = state(app).accounts.saves();
            let save = match history.and_then(|key| saves.iter().find(|s| game::history_key(s).as_deref() == Some(key))) {
                Some(save) => Some(save.clone()),
                None => choose(app, &json!({ "key": text(args, "account") }), |s| game::Region::of(s).is_some())?,
            };
            let Some(save) = save else { return Ok(Value::Null) };
            let (name, text) = read_history_for(app, &save).await?;
            Ok(json!({ "key": save.key(), "files": [{ "name": name, "text": text }] }))
        }
        "pendingGachaHistory" => Ok(state(app).pending.lock().unwrap().gacha_history.take().unwrap_or(Value::Null)),
        "pendingSongProgress" => Ok(state(app).pending.lock().unwrap().song_progress.take().unwrap_or(Value::Null)),
        "siteRoute" => {
            let state = state(app);
            if let Some(direct) = args.get("direct").and_then(Value::as_bool) {
                if state.route_port.is_some() {
                    state.set_direct(app, direct).await;
                }
            }
            Ok(json!({ "direct": state.route.is_direct(), "available": state.route_port.is_some() }))
        }
        "pendingPage" => {
            // On Android the launching link is readable only once the activity has started.
            let app_state = state(app);
            let launch = {
                let mut pending = app_state.pending.lock().unwrap();
                let first = !pending.launch_link_seen;
                pending.launch_link_seen = true;
                first
            };
            if launch {
                use tauri_plugin_deep_link::DeepLinkExt;
                let saves = app.deep_link().get_current().ok().flatten().into_iter().flatten()
                    .any(|url| url.scheme() == "haneoka" && url.host_str() == Some("saves"));
                if saves {
                    app_state.pending.lock().unwrap().page = Some("saves.html".into());
                }
            }
            let page = app_state.pending.lock().unwrap().page.take();
            Ok(page.map(Value::from).unwrap_or(Value::Null))
        }
        "pendingBoxImport" => Ok(state(app).pending.lock().unwrap().box_import.take().unwrap_or(Value::Null)),
        "appInfo" => {
            let state = state(app);
            Ok(json!({
                "origins": crate::ORIGINS,
                "chosen": state.remembered_origin(),
                "locale": state.preference("locale"),
                "theme": state.preference("theme"),
                "version": env!("CARGO_PKG_VERSION"),
                "platform": std::env::consts::OS,
            }))
        }
        "chooseOrigin" => Ok(json!(state(app).choose_origin(text(args, "origin").unwrap_or_default()))),
        "theme" => {
            state(app).set_preference("theme", args.clone());
            Ok(Value::Null)
        }
        "playerLink" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            Ok(player_link(linked_players(app, "GET", "/api/v1/account/game-accounts", None).await?, &save))
        }
        "linkPlayer" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let body = json!({
                "server": save.server(),
                "profileId": save.profile_id,
                "name": save.name,
                "visibility": if args["public"].as_bool().unwrap_or(true) { "public" } else { "private" },
                "savedAt": save.modified_at().map(|t| t.timestamp_millis()),
                "summary": args["summary"],
            });
            Ok(player_link(linked_players(app, "PUT", "/api/v1/account/game-accounts", Some(body)).await?, &save))
        }
        "unlinkPlayer" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let path = format!("/api/v1/account/game-accounts/{}/{}", save.server().unwrap_or("intl"), save.profile_id);
            Ok(player_link(linked_players(app, "DELETE", &path, None).await?, &save))
        }
        "saveDetail" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            Ok(export::detail(&save))
        }
        "teamPackage" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            Ok(json!(export::team_package(&save)))
        }
        "sendBox" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let server = save.server().ok_or("save_import_server")?;
            let save = refreshed(app, save).await;
            state(app).pending.lock().unwrap().box_import = Some(box_import(&save, None));
            Ok(json!({ "server": server }))
        }
        "sendSongProgress" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let progress = song_progress(app, &save).await;
            state(app).pending.lock().unwrap().song_progress = Some(progress);
            Ok(json!({ "server": save.server() }))
        }
        "readGachaHistory" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let (name, text) = read_history_for(app, &save).await?;
            state(app).pending.lock().unwrap().gacha_history = Some(json!({ "key": save.key(), "files": [{ "name": name, "text": text }] }));
            Ok(json!({ "server": save.server() }))
        }
        "ready" => {
            if let Some(origin) = window.url().ok().as_ref().and_then(crate::site_origin) {
                crate::site_ready(app, origin, text(args, "locale").unwrap_or("en"));
            }
            Ok(Value::Null)
        }
        "signIn" => {
            let origin = crate::current_origin(app);
            let provider = text(args, "provider").ok_or("provider")?;
            let result = sign_in::sign_in(app, &state(app).sign_in, &origin, provider).await?;
            Ok(result.map_or(Value::Null, |(code, verifier)| json!({ "code": code, "verifier": verifier })))
        }
        "orientation" => {
            #[cfg(target_os = "android")]
            app.device().call::<Value, _>(method, args).await?;
            Ok(Value::Null)
        }
        #[cfg(mobile)]
        "audioPlayback" => {
            if window.url().ok().as_ref().and_then(crate::site_origin).is_none() {
                return Err("origin".into());
            }
            if let Some(queue) = args.get("queue").and_then(Value::as_array) {
                for track in queue {
                    for field in ["source", "artwork"] {
                        let Some(raw) = text(track, field) else {
                            if field == "artwork" { continue; }
                            return Err("audio_url".into());
                        };
                        let url = url::Url::parse(raw).map_err(|_| "audio_url")?;
                        if !matches!(url.scheme(), "http" | "https")
                            || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some()
                        {
                            return Err("audio_url".into());
                        }
                    }
                }
            }
            app.device().call(method, args).await
        }
        "systemBars" => {
            #[cfg(mobile)]
            app.device().call::<Value, _>(method, args).await?;
            Ok(Value::Null)
        }
        "fullscreen" => {
            #[cfg(desktop)]
            window.set_fullscreen(args.get("active").and_then(Value::as_bool).unwrap_or(false)).map_err(|e| e.to_string())?;
            #[cfg(target_os = "android")]
            app.device().call::<Value, _>(method, args).await?;
            Ok(Value::Null)
        }
        "download" => {
            let data = base64::engine::general_purpose::STANDARD.decode(text(args, "data").unwrap_or_default()).map_err(|e| e.to_string())?;
            Ok(json!(save_file(app, text(args, "name").unwrap_or("download"), data).await?))
        }
        "readGameLog" => {
            if !crate::local_page(&window.url().map_err(|error| error.to_string())?)
                && crate::site_origin(&window.url().map_err(|error| error.to_string())?).is_none()
            {
                return Err("origin".into());
            }
            Ok(match read_game_log(app, text(args, "source"), None, None).await? {
                Some((text, name, package)) => {
                    if let Some(log) = haneoka_core::device_log::latest(&text) {
                        *state(app).log_session.lock().unwrap() = Some(game::Session::from_log(&log));
                    }
                    json!({ "text": text, "name": name, "package": package })
                }
                None => Value::Null,
            })
        }
        "gameLogImport" => {
            if crate::site_origin(&window.url().map_err(|error| error.to_string())?).is_none()
                && !crate::local_page(&window.url().map_err(|error| error.to_string())?)
            {
                return Err("origin".into());
            }
            let source = text(args, "source");
            let Some((text, name, package)) = read_game_log(app, source, None, None).await? else {
                return if source == Some("files") { Ok(Value::Null) } else { Err("game_log_empty".into()) };
            };
            let session = haneoka_core::device_log::latest(&text).ok_or("game_log_no_session")?;
            let release = GameRelease::from_package(&package).unwrap_or_else(|| {
                match haneoka_core::save::region_of_profile(&session.player_id) {
                    Some("jp") => GameRelease::Jp,
                    _ => GameRelease::IntlOfficial,
                }
            });
            let updated = game::import_account(
                &session, release, format!("DeviceLogs/{name}"), platform::game_proxy().as_ref(),
            ).await.map_err(|error| error.0.to_owned())?;
            let key = state(app).accounts.put(updated).map_err(|error| error.to_string())?.key();
            remember_session(app, key.clone(), game::Session::from_log(&session));
            queue_imports(app, &window, std::slice::from_ref(&key))?;
            Ok(json!({ "key": key }))
        }
        "saveSources" => {
            let mut sources = vec!["files"];
            #[cfg(desktop)]
            sources.extend(["folder", "adb", "iosBackup"]);
            #[cfg(target_os = "android")]
            sources.extend(["folder", "shizuku", "gameFolder"]);
            Ok(json!({ "sources": sources, "releases": GameRelease::ALL.iter().map(|r| r.package_id()).collect::<Vec<_>>() }))
        }
        "readFiles" => {
            let release = release_arg(args);
            let folder = args.get("folder").and_then(Value::as_bool).unwrap_or(false);
            let collector = if folder {
                #[cfg(desktop)]
                {
                    let Some(path) = pick_folder(app).await else { return Ok(Value::Null) };
                    if let Some(log) = log_in_folder(&path) {
                        *state(app).log_session.lock().unwrap() = Some(game::Session::from_log(&log));
                    }
                    tauri::async_runtime::spawn_blocking(move || {
                        let mut collector = SaveCollector::new();
                        haneoka_core::files::FileSource { collector: &mut collector, release }.add_path(&path);
                        collector
                    })
                    .await
                    .map_err(|e| e.to_string())?
                }
                #[cfg(target_os = "android")]
                {
                    let picked: Value = app.device().call("grantGameFolder", json!({})).await?;
                    let Some(uri) = text(&picked, "uri") else { return Ok(Value::Null) };
                    let batch = app.device().folder_read(uri).await?;
                    let id = batch.id;
                    let collector = tauri::async_runtime::spawn_blocking(move || {
                        let mut collector = SaveCollector::new();
                        let mut source = haneoka_core::files::FileSource { collector: &mut collector, release };
                        for file in batch.files {
                            if let Ok(bytes) = std::fs::read(&file.path) {
                                let modified = chrono::DateTime::from_timestamp_millis(file.modified).filter(|_| file.modified > 0);
                                source.add_bytes(&bytes, &file.source, modified);
                            }
                        }
                        collector
                    }).await;
                    app.device().release(&id).await;
                    collector.map_err(|e| e.to_string())?
                }
                #[cfg(target_os = "ios")]
                return Err("unsupported: folder".into());
            } else {
                let Some(files) = pick_files(app).await else { return Ok(Value::Null) };
                let mut picked = Vec::new();
                for path in files {
                    if let Some(file) = read_picked(app, path).await {
                        picked.push(file);
                    }
                }
                tauri::async_runtime::spawn_blocking(move || {
                    let mut collector = SaveCollector::new();
                    let mut source = haneoka_core::files::FileSource { collector: &mut collector, release };
                    for (bytes, name) in &picked {
                        source.add_bytes(bytes, name, None);
                    }
                    collector
                })
                .await
                .map_err(|e| e.to_string())?
            };
            imported(app, &window, collector)
        }
        #[cfg(desktop)]
        "adbDevices" => {
            let adb = adb(app)?;
            let devices = adb.devices().await.map_err(|e| e.0)?;
            let mut out = Vec::new();
            for device in devices {
                let releases = if device.state == "device" {
                    adb.installed(&device.serial).await.unwrap_or_default().iter().map(|r| r.package_id()).collect()
                } else {
                    Vec::new()
                };
                out.push(json!({ "serial": device.serial, "state": device.state, "model": device.model, "releases": releases }));
            }
            Ok(Value::Array(out))
        }
        #[cfg(desktop)]
        "adbPair" => {
            let adb = adb(app)?;
            Ok(json!(adb.pair(text(args, "address").ok_or("address")?, text(args, "code").ok_or("code")?).await.map_err(|e| e.0)?))
        }
        #[cfg(desktop)]
        "adbConnect" => {
            let adb = adb(app)?;
            Ok(json!(adb.connect(text(args, "address").ok_or("address")?).await.map_err(|e| e.0)?))
        }
        #[cfg(desktop)]
        "adbRead" => {
            let adb = adb(app)?;
            let serial = text(args, "serial").ok_or("serial")?;
            let releases = match release_arg(args) {
                Some(release) => vec![release],
                None => adb.installed(serial).await.map_err(|e| e.0)?,
            };
            let mut collector = SaveCollector::new();
            for release in releases {
                adb.scan(serial, release, &mut collector).await.map_err(|e| e.0)?;
            }
            imported(app, &window, collector)
        }
        #[cfg(desktop)]
        "iosBackups" => {
            let folders = if args.get("pick").and_then(Value::as_bool).unwrap_or(false) {
                match pick_folder(app).await {
                    Some(folder) => vec![folder],
                    None => return Ok(Value::Null),
                }
            } else {
                haneoka_core::ios_backup::default_folders()
            };
            let backups = tauri::async_runtime::spawn_blocking(move || {
                folders.iter().flat_map(|f| haneoka_core::ios_backup::find(f)).collect::<Vec<_>>()
            })
            .await
            .map_err(|e| e.to_string())?;
            Ok(json!(backups))
        }
        #[cfg(desktop)]
        "iosBackupRead" => {
            let path = std::path::PathBuf::from(text(args, "path").ok_or("path")?);
            let password = text(args, "password").map(str::to_owned);
            let collector = tauri::async_runtime::spawn_blocking(move || {
                let mut collector = SaveCollector::new();
                haneoka_core::ios_backup::scan(&path, password.as_deref(), &mut collector).map(|_| collector)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            imported(app, &window, collector)
        }
        "deviceStatus" => app.device().status().await,
        "shizukuRequest" | "openShizuku" => app.device().call(method, json!({})).await,
        "shizukuRead" => {
            let releases = match release_arg(args) {
                Some(release) => vec![release],
                None => GameRelease::ALL.to_vec(),
            };
            let mut batches = Vec::new();
            let mut errors = Vec::new();
            for release in releases {
                match app.device().shizuku_read(release.package_id()).await {
                    Ok(batch) => batches.push(batch),
                    Err(error) => errors.push(error),
                }
            }
            let mut result = read_batches(app, &window, batches).await?;
            if result["keys"].as_array().is_some_and(Vec::is_empty) && !errors.is_empty() {
                return Err(errors.remove(0));
            }
            result["unreadable"] = json!(result["unreadable"].as_u64().unwrap_or(0) + errors.len() as u64);
            Ok(result)
        }
        "gameFolder" => {
            let mut uris: Vec<String> = Vec::new();
            if let Some(release) = release_arg(args) {
                let granted: Value = app.device().call("grantGameFolder", json!({ "packageId": release.package_id() })).await?;
                match granted.get("uri").and_then(Value::as_str) {
                    Some(uri) => uris.push(uri.to_owned()),
                    None => return Ok(Value::Null),
                }
            } else {
                let granted: Value = app.device().call("grantedFolders", json!({})).await?;
                uris.extend(granted["folders"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
            }
            let mut batches = Vec::new();
            for uri in uris {
                batches.push(app.device().folder_read(&uri).await?);
            }
            read_batches(app, &window, batches).await
        }
        "refreshGameAccount" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            let updated = refresh_game_save(app, &save).await?;
            let key = state(app).accounts.put(updated).map_err(|e| e.to_string())?.key();
            queue_imports(app, &window, std::slice::from_ref(&key))?;
            Ok(Value::Null)
        }
        "exportGameAccount" => {
            let save = state(app).accounts.find(text(args, "key").ok_or("key")?).ok_or("save_not_found")?;
            Ok(json!(save_file(app, &format!("haneoka-save-{}.json", save.profile_id), export::full(&save)).await?))
        }
        "deleteGameAccount" => {
            let key = text(args, "key").ok_or("key")?;
            state(app).accounts.remove(key).map_err(|e| e.to_string())?;
            state(app).verified_log_sessions.lock().unwrap().remove(key);
            crate::save_import::forget(&state(app), key)?;
            accounts_changed(&window);
            Ok(Value::Null)
        }
        #[cfg(debug_assertions)]
        "log" => {
            eprintln!("page log: {args}");
            Ok(Value::Null)
        }
        _ => Err(format!("unsupported: {method}")),
    }
}

/// Files the phone staged; each batch is released once read.
async fn read_batches(app: &AppHandle, window: &WebviewWindow, batches: Vec<tauri_plugin_haneoka_device::Batch>) -> Result<Value> {
    let mut collector = SaveCollector::new();
    for batch in batches {
        for file in &batch.files {
            let Ok(bytes) = tokio::fs::read(&file.path).await else { continue };
            collector.offer(
                &bytes,
                &haneoka_core::save::SaveCandidate {
                    source: file.source.clone(),
                    group: Some(file.group.clone()),
                    modified_at: (file.modified > 0).then(|| chrono::DateTime::from_timestamp_millis(file.modified)).flatten(),
                    release: GameRelease::from_package(&file.package),
                },
            );
        }
        app.device().release(&batch.id).await;
    }
    imported(app, window, collector)
}

#[tauri::command]
pub async fn bridge(app: AppHandle, window: WebviewWindow, method: String, args: Value) -> Result<Value> {
    let page = window.url().map_err(|e| e.to_string())?;
    if crate::site_origin(&page).is_none() && !crate::local_page(&page) {
        return Err("origin".into());
    }
    if method.starts_with("offline") {
        if !crate::local_page(&page) && !matches!(method.as_str(), "offlineEnqueue" | "offlineStatus") {
            return Err("origin".into());
        }
        let origin = crate::current_origin(&app);
        return state(&app).offline.command(&window, &origin, &method, &args).await;
    }
    dispatch(&app, &window, &method, &args).await
}
