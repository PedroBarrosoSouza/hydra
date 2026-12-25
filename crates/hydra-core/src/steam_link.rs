//! Steam games and their installed executables: a game Steam
//! installed gets its launch executable from `appinfo.vdf` (else from
//! Hydra's executable catalogue), and a game Steam uninstalled loses its
//! stale path.
//!
//! Everything here blocks (disk, the catalogue request): call it on a
//! worker thread. The follow-ups (cloud save sync, achievements, the
//! library refresh) belong to the caller, which gets the linked keys.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use hydra_db::{Db, keys};
use serde_json::{Map, Value, json};

use crate::api::HydraApi;
use crate::executables::{self, Scope};
use crate::{library_actions, scan, steam_apps};

type Obj = Map<String, Value>;

fn text<'a>(game: &'a Obj, key: &str) -> Option<&'a str> {
    game.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn flag(game: &Obj, key: &str) -> bool {
    game.get(key).and_then(Value::as_bool) == Some(true)
}

fn is_steam_game(game: &Obj) -> bool {
    text(game, "shop") == Some("steam") && !flag(game, "isDeleted")
}

fn is_link_candidate(game: &Obj) -> bool {
    is_steam_game(game) && text(game, "executablePath").is_none()
}

fn same_file(a: &Path, b: &Path) -> bool {
    let normalize = |p: &Path| {
        let text = p.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normalize(a) == normalize(b)
}

/// The Steam folder and its libraries.
#[derive(Clone, Debug, Default)]
pub struct SteamPaths {
    pub steam: Option<PathBuf>,
    pub libraries: Vec<PathBuf>,
}

impl SteamPaths {
    pub fn detect() -> Self {
        let steam = steam_apps::steam_location();
        let libraries = steam
            .as_deref()
            .map(steam_apps::library_folders)
            .unwrap_or_default();
        Self { steam, libraries }
    }

    fn app_infos(&self, app_ids: HashSet<String>) -> HashMap<String, steam_apps::AppInfo> {
        let Some(steam) = &self.steam else {
            return HashMap::new();
        };
        steam_apps::read_steam_app_info(steam, &app_ids).unwrap_or_else(|error| {
            log::error!(
                target: "steam-sync",
                "Failed to read Steam app info from {} {error}",
                steam.display()
            );
            HashMap::new()
        })
    }
}

/// Inside a library's `steamapps/common`, gone, and the library itself
/// still there (not an unplugged drive).
pub fn is_stale_library_executable(executable: &str, libraries: &[PathBuf]) -> bool {
    let file = Path::new(executable);
    let Some(library) = libraries
        .iter()
        .find(|l| steam_apps::is_inside(file, &l.join("steamapps").join("common")))
    else {
        return false;
    };
    !file.exists() && library.join("steamapps").exists()
}

/// Steam's launch entry, else the catalogue's.
fn find_executable(
    object_id: &str,
    install_directory: &Path,
    app_infos: &HashMap<String, steam_apps::AppInfo>,
) -> Option<(PathBuf, &'static str)> {
    if let Some(found) = app_infos
        .get(object_id)
        .and_then(|info| steam_apps::resolve_executable(info, install_directory))
    {
        return Some((found, "appinfo"));
    }
    let known = executables::for_game("steam", object_id)?;
    executables::find_in_folder(install_directory, &known, Scope::Installation, None)
        .map(|found| (found, "catalogue"))
}

/// Sets the path unless the game changed meanwhile.
fn link_executable(db: &Db, key: &str, previous: Option<&str>, executable: &str) -> bool {
    let mut linked = false;
    let _ = library_actions::update_game_record(db, key, |game| {
        if flag(game, "isDeleted")
            || text(game, "executablePath") != previous
            || previous.is_some_and(|p| library_actions::is_manual_executable(game, p))
        {
            return;
        }
        linked = true;
        game.insert("executablePath".into(), json!(executable));
        game.insert(
            "executablePathUpdatedAt".into(),
            json!(library_actions::now_iso()),
        );
    });
    linked
}

fn link_candidate(
    db: &Db,
    object_id: &str,
    install_directory: &Path,
    app_infos: &HashMap<String, steam_apps::AppInfo>,
) -> bool {
    let Some((executable, source)) = find_executable(object_id, install_directory, app_infos)
    else {
        return false;
    };
    let executable = executable.to_string_lossy().into_owned();
    if !link_executable(db, &keys::game("steam", object_id), None, &executable) {
        return false;
    }
    log::info!(
        target: "steam-sync",
        "Linked {source} executable for Steam game {object_id}: {executable}"
    );
    true
}

fn game(db: &Db, steam_app_id: &str) -> Option<Obj> {
    db.get_in(keys::GAMES, &keys::game("steam", steam_app_id))
}

/// Links one game, when Steam has it fully installed.
pub fn link_game(db: &Db, api: &HydraApi, paths: &SteamPaths, steam_app_id: &str) -> bool {
    if !game(db, steam_app_id).is_some_and(|g| is_link_candidate(&g)) {
        return false;
    }
    let Some(install) = steam_apps::find_installed_app(steam_app_id, &paths.libraries)
        .map(|app| app.install_directory)
    else {
        return false;
    };
    let infos = paths.app_infos(HashSet::from([steam_app_id.to_string()]));
    executables::ensure_games(api, [steam_app_id], false);
    link_candidate(db, steam_app_id, &install, &infos)
}

/// Drops the path of a game Steam uninstalled.
fn clear_stale(db: &Db, paths: &SteamPaths, steam_app_id: &str) -> bool {
    let Some(current) = game(db, steam_app_id) else {
        return false;
    };
    let Some(executable) = text(&current, "executablePath").map(str::to_string) else {
        return false;
    };
    if !is_steam_game(&current) || !is_stale_library_executable(&executable, &paths.libraries) {
        return false;
    }
    let mut cleared = false;
    let _ = library_actions::update_game_record(db, &keys::game("steam", steam_app_id), |game| {
        if text(game, "executablePath") != Some(executable.as_str()) {
            return;
        }
        cleared = true;
        game.insert("executablePath".into(), Value::Null);
        game.insert("executablePathUpdatedAt".into(), Value::Null);
        game.insert("installedSizeInBytes".into(), Value::Null);
    });
    if cleared {
        log::info!(
            target: "steam-sync",
            "Cleared missing Steam executable for {steam_app_id}: {executable}"
        );
    }
    cleared
}

/// What [`refresh_game`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refresh {
    pub cleared: bool,
    pub linked: bool,
}

impl Refresh {
    pub fn changed(self) -> bool {
        self.cleared || self.linked
    }
}

/// Drops a path Steam uninstalled, then links the installed one.
pub fn refresh_game(db: &Db, api: &HydraApi, paths: &SteamPaths, steam_app_id: &str) -> Refresh {
    let cleared = clear_stale(db, paths, steam_app_id);
    let linked = link_game(db, api, paths, steam_app_id);
    Refresh { cleared, linked }
}

fn clear_missing(db: &Db, paths: &SteamPaths, games: &[(String, Obj)]) -> Vec<String> {
    let mut cleared = Vec::new();
    for (key, game) in games {
        let Some(executable) = text(game, "executablePath").map(str::to_string) else {
            continue;
        };
        if !scan::executable_gone(&executable, &paths.libraries) {
            continue;
        }
        let mut did_clear = false;
        let _ = library_actions::update_game_record(db, key, |current| {
            if text(current, "executablePath") != Some(executable.as_str()) {
                return;
            }
            did_clear = true;
            current.insert("executablePath".into(), Value::Null);
            current.insert("executablePathUpdatedAt".into(), Value::Null);
            current.insert("installedSizeInBytes".into(), Value::Null);
        });
        if did_clear {
            log::info!(
                "[ClearMissingExecutables] Cleared missing executable for {key}: {executable}"
            );
            cleared.push(key.clone());
        }
    }
    cleared
}

fn is_guessed_executable(object_id: &str, executable: &Path) -> bool {
    let Some(name) = executable
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
    else {
        return false;
    };
    executables::for_game("steam", object_id)
        .is_some_and(|known| known.iter().any(|k| k.exe == name))
}

fn steam_executable_for(
    object_id: &str,
    current: &Path,
    install_directory: &Path,
    app_infos: &HashMap<String, steam_apps::AppInfo>,
) -> Option<PathBuf> {
    if !steam_apps::is_inside(current, install_directory) {
        return None;
    }
    let info = app_infos.get(object_id)?;
    let launch = steam_apps::launch_executables(info, install_directory);
    let best = launch.first()?;
    if launch.iter().any(|path| same_file(path, current)) {
        return None;
    }
    Some(best.clone())
}

fn correct_executable(db: &Db, object_id: &str, current: &str, steam_executable: &Path) -> bool {
    if !is_guessed_executable(object_id, Path::new(current)) {
        return false;
    }
    let executable = steam_executable.to_string_lossy().into_owned();
    if !link_executable(
        db,
        &keys::game("steam", object_id),
        Some(current),
        &executable,
    ) {
        return false;
    }
    log::info!(
        target: "steam-sync",
        "Replaced executable of Steam game {object_id} with Steam's launch executable: {current} -> {executable}"
    );
    true
}

enum Pending {
    Link(PathBuf),
    Correct { current: String, steam: PathBuf },
}

#[derive(Debug, Default)]
pub struct LinkOutcome {
    pub linked: Vec<String>,
    pub cleared: usize,
}

impl LinkOutcome {
    pub fn changed(&self) -> bool {
        self.cleared > 0 || !self.linked.is_empty()
    }
}

pub fn link_installed(
    db: &Db,
    api: &HydraApi,
    paths: &SteamPaths,
    progress: &(dyn Fn(usize, usize) + Sync),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> LinkOutcome {
    let games: Vec<(String, Obj)> = db
        .entries::<Obj>(keys::GAMES)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, g)| is_steam_game(g))
        .collect();
    let mut outcome = LinkOutcome {
        linked: Vec::new(),
        cleared: clear_missing(db, paths, &games).len(),
    };
    let current: Vec<(String, Option<String>)> = games
        .iter()
        .filter_map(|(key, _)| db.get_in::<Obj>(keys::GAMES, key))
        .filter(is_steam_game)
        .filter_map(|g| {
            let object_id = text(&g, "objectId")?.to_string();
            let executable = text(&g, "executablePath").map(str::to_string);
            if executable
                .as_deref()
                .is_some_and(|e| library_actions::is_manual_executable(&g, e))
            {
                return None;
            }
            Some((object_id, executable))
        })
        .collect();
    let wanted: HashSet<String> = current.iter().map(|(id, _)| id.clone()).collect();
    let installs = steam_apps::app_install_directories(&wanted, &paths.libraries);
    let installed: Vec<(String, Option<String>, PathBuf)> = current
        .into_iter()
        .filter_map(|(id, executable)| {
            let install = installs.get(&id)?.clone();
            Some((id, executable, install))
        })
        .collect();
    let total = installed.len();
    progress(0, total);
    if total == 0 || cancelled() {
        return outcome;
    }
    let infos = paths.app_infos(installed.iter().map(|(id, _, _)| id.clone()).collect());
    let work: Vec<(String, Pending)> = installed
        .into_iter()
        .filter_map(|(id, executable, install)| {
            let pending = match executable {
                None => Pending::Link(install),
                Some(current) => {
                    let steam = steam_executable_for(&id, Path::new(&current), &install, &infos)?;
                    Pending::Correct { current, steam }
                }
            };
            Some((id, pending))
        })
        .collect();
    executables::ensure_games(api, work.iter().map(|(id, _)| id.as_str()), true);
    let skipped = total - work.len();
    progress(skipped, total);
    for (index, (object_id, pending)) in work.into_iter().enumerate() {
        if cancelled() {
            break;
        }
        let changed = match &pending {
            Pending::Link(install) => link_candidate(db, &object_id, install, &infos),
            Pending::Correct { current, steam } => {
                correct_executable(db, &object_id, current, steam)
            }
        };
        if changed {
            outcome.linked.push(object_id);
        }
        progress(skipped + index + 1, total);
    }
    outcome
}

/// Reconcile Steam's local inventory without importing an account's owned games.
pub fn discover_installed(db: &Db, paths: &SteamPaths) -> bool {
    reconcile_installed(
        db,
        paths,
        steam_apps::installed_apps(&paths.libraries),
        None,
    )
}

/// Reconcile only the manifests affected by a watch event.
pub fn discover_changed(db: &Db, paths: &SteamPaths, app_ids: &[String]) -> bool {
    let keys = app_ids.iter().map(|id| keys::game("steam", id)).collect();
    let apps = app_ids
        .iter()
        .filter_map(|id| steam_apps::find_installed_app(id, &paths.libraries))
        .collect();
    reconcile_installed(db, paths, apps, Some(&keys))
}

fn reconcile_installed(
    db: &Db,
    paths: &SteamPaths,
    apps: Vec<steam_apps::InstalledApp>,
    affected_keys: Option<&HashSet<String>>,
) -> bool {
    let ids = apps.iter().map(|app| app.app_id.clone()).collect();
    let infos = paths.app_infos(ids);
    let installs: HashMap<_, _> = apps
        .into_iter()
        .filter(|app| steam_apps::is_game(infos.get(&app.app_id)))
        .map(|app| {
            let executable = infos
                .get(&app.app_id)
                .and_then(|info| steam_apps::resolve_executable(info, &app.install_directory));
            (keys::game("steam", &app.app_id), (app, executable))
        })
        .collect();

    library_actions::with_write_lock(|| {
        let Ok(records) = db.entries::<Obj>(keys::GAMES) else {
            return false;
        };
        let claimed: Vec<_> = records
            .iter()
            .filter(|(_, row)| !flag(row, "isDeleted") && text(row, "shop") != Some("steam"))
            .filter_map(|(_, row)| text(row, "executablePath").map(Path::new))
            .collect();
        let existing: HashMap<_, _> = records
            .iter()
            .map(|(key, row)| (key.as_str(), row))
            .collect();
        let mut changed = false;
        for (key, row) in &records {
            if affected_keys.is_none_or(|keys| keys.contains(key))
                && flag(row, "steamInstalled")
                && !installs.contains_key(key)
            {
                let mut row = row.clone();
                row.remove("steamInstalled");
                if let Some(path) = text(&row, "executablePath")
                    && is_stale_library_executable(path, &paths.libraries)
                    && !library_actions::is_manual_executable(&row, path)
                {
                    row.insert("executablePath".into(), Value::Null);
                    row.insert("executablePathUpdatedAt".into(), Value::Null);
                    row.insert("installedSizeInBytes".into(), Value::Null);
                }
                changed |= db.put_in(keys::GAMES, key, &row).is_ok();
            }
        }
        for (key, (app, executable)) in installs {
            let previous = existing.get(key.as_str()).copied();
            if previous.is_some_and(|row| flag(row, "isDeleted")) {
                continue;
            }
            if previous.is_none()
                && claimed
                    .iter()
                    .any(|path| steam_apps::is_inside(path, &app.install_directory))
            {
                continue;
            }
            let title = app
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&app.app_id);
            let mut row = previous.cloned().unwrap_or_else(|| {
                json!({
                    "shop": "steam",
                    "objectId": app.app_id,
                    "title": title,
                    "remoteId": null,
                    "isDeleted": false,
                    "steamLocalDiscovery": true,
                    "playTimeInMilliseconds": 0,
                    "addedToLibraryAt": library_actions::now_iso(),
                })
                .as_object()
                .unwrap()
                .clone()
            });
            row.insert("steamInstalled".into(), Value::Bool(true));
            if text(&row, "executablePath").is_none()
                && let Some(executable) = executable
            {
                row.insert("executablePath".into(), json!(executable.to_string_lossy()));
                row.insert(
                    "executablePathUpdatedAt".into(),
                    json!(library_actions::now_iso()),
                );
            }
            if previous != Some(&row) {
                changed |= db.put_in(keys::GAMES, &key, &row).is_ok();
            }
        }
        changed
    })
}

/// Fetch Hydra's catalogue artwork off the watcher thread. The normal shop
/// cache also serves these assets to the rest of the app.
pub fn hydrate_installed_artwork(db: &Db, api: &HydraApi, app_ids: &[String]) -> bool {
    use rayon::prelude::*;

    app_ids
        .par_iter()
        .map(|id| match scan::game_assets(db, api, id) {
            Ok(assets) => assets.is_some(),
            Err(error) => {
                log::debug!(target: "steam-sync", "Could not load artwork for {id}: {error}");
                false
            }
        })
        .reduce(|| false, |a, b| a || b)
}

/// Installed Steam IDs eligible for catalogue artwork.
pub fn installed_artwork_ids(db: &Db) -> Vec<String> {
    db.values::<Obj>(keys::GAMES)
        .unwrap_or_default()
        .into_iter()
        .filter(|game| is_steam_game(game) && flag(game, "steamInstalled"))
        .filter_map(|game| {
            let id = text(&game, "objectId")?;
            steam_apps::is_valid_app_id(id).then(|| id.to_string())
        })
        .collect()
}

/// Whether the Steam game is in the library and not deleted.
pub fn is_library_game(db: &Db, steam_app_id: &str) -> bool {
    game(db, steam_app_id).is_some_and(|g| is_steam_game(&g))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Collection;

    #[test]
    fn discovers_installed_games_without_an_account_or_executable() {
        let root = std::env::temp_dir().join(format!("hydra-steam-{}", uuid::Uuid::new_v4()));
        let steamapps = root.join("steamapps");
        let second = root.join("secondary");
        for folder in [&steamapps, &second.join("steamapps")] {
            std::fs::create_dir_all(folder.join("common/Test Game")).unwrap();
            std::fs::write(
                folder.join("appmanifest_42.acf"),
                r#""AppState" { "appid" "42" "name" "Test Game" "StateFlags" "4" "installdir" "Test Game" }"#,
            )
            .unwrap();
        }
        std::fs::write(
            steamapps.join("appmanifest_43.acf"),
            r#""AppState" { "appid" "43" "name" "Downloading" "StateFlags" "2" "installdir" "Test Game" }"#,
        )
        .unwrap();
        let db = Db::open(root.join("db")).unwrap();
        let paths = SteamPaths {
            steam: None,
            libraries: vec![root.clone(), second.clone()],
        };
        assert!(discover_installed(&db, &paths));
        let rows = crate::library::load_library(&db, Collection::Visible, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title(), "Test Game");
        assert_eq!(crate::library::game_source(&rows[0]), "steam");
        assert!(rows[0].is_installed());
        assert!(rows[0].executable_path().is_none());
        assert_eq!(
            rows[0].str("steamFallbackCoverUrl"),
            Some(crate::library_sync::steam_cover_url("42").as_str())
        );
        assert_eq!(installed_artwork_ids(&db), ["42"]);
        assert!(
            crate::library_sync::upload_candidates(&db.entries(keys::GAMES).unwrap()).is_empty()
        );
        assert!(!discover_installed(&db, &paths));

        std::fs::remove_file(steamapps.join("appmanifest_42.acf")).unwrap();
        assert!(!discover_installed(&db, &paths));
        std::fs::remove_file(second.join("steamapps/appmanifest_42.acf")).unwrap();
        assert!(!discover_changed(&db, &paths, &["43".to_string()]));
        assert!(discover_changed(&db, &paths, &["42".to_string()]));
        assert!(
            crate::library::load_library(&db, Collection::Visible, None)
                .unwrap()
                .is_empty()
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
