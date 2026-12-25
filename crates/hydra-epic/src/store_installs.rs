//! Games installed by the Epic Games Store: the store's install records on
//! this machine, and adopting the owned ones as installed games (Legendary
//! imports the `.egstore` data; the game files are only read).
//!
//! Sources, first match per artifact wins:
//! 1. `%PROGRAMDATA%\Epic\EpicGamesLauncher\Data\Manifests\*.item`;
//! 2. `%LOCALAPPDATA%\com.epicgames.eglv2\installations.jsonl` (launcher v2,
//!    the last record per installation; removed ones are skipped below too);
//! 3. `%PROGRAMDATA%\Epic\UnrealEngineLauncher\LauncherInstalled.dat`, for
//!    folders that still exist.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hydra_core::library_actions;
use hydra_db::{Db, keys};
use serde_json::{Map, Value, json};

use crate::cancel::Cancel;
use crate::protocol::is_record;
use crate::runner::EPIC_SESSION_MAX_FILE_BYTES;

const INSTALLATION_LIST_MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreInstall {
    pub artifact_id: String,
    pub namespace: Option<String>,
    pub item_id: Option<String>,
    pub install_location: String,
    pub display_name: Option<String>,
}

impl StoreInstall {
    /// The catalogue key shared by launcher detection and library imports.
    fn object_id(&self) -> Option<String> {
        let id = format!(
            "{}:{}",
            self.namespace.as_deref()?,
            self.item_id.as_deref()?
        );
        crate::library::is_epic_object_id(&id).then_some(id)
    }

    fn installed(&self) -> bool {
        let path = Path::new(&self.install_location);
        path.is_absolute() && path.is_dir()
    }
}

/// Locate the game's current install before handing off to the Epic Games Launcher.
pub fn launch_uri(installations: &[StoreInstall], object_id: &str) -> Option<String> {
    let install = installations
        .iter()
        .find(|install| install.object_id().as_deref() == Some(object_id) && install.installed())?;
    let namespace = install.namespace.as_deref()?;
    let item_id = install.item_id.as_deref()?;
    [namespace, item_id, &install.artifact_id].into_iter()
        .all(crate::installation::is_safe_artifact)
        .then(|| format!(
            "com.epicgames.launcher://apps/{namespace}%3A{item_id}%3A{}?action=launch&silent=true",
            install.artifact_id,
        ))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// One `.item` file.
pub fn parse_item(input: &Value) -> Option<StoreInstall> {
    if !is_record(input) || input.get("bIsIncompleteInstall") == Some(&Value::Bool(true)) {
        return None;
    }
    Some(StoreInstall {
        artifact_id: text(input, "AppName")?,
        install_location: text(input, "InstallLocation")?,
        namespace: text(input, "CatalogNamespace"),
        item_id: text(input, "CatalogItemId"),
        display_name: text(input, "DisplayName"),
    })
}

fn strip_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

/// `installations.jsonl`: (installations, removed artifact ids)
pub fn parse_launcher_installations(content: &str) -> (Vec<StoreInstall>, HashSet<String>) {
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut artifacts: HashMap<String, String> = HashMap::new();
    for line in strip_bom(content).split('\n') {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = record
            .get("installationId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(artifact) = record
            .get("artifactId")
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
        {
            artifacts.insert(id.clone(), artifact.to_string());
        }
        if !latest.contains_key(&id) {
            order.push(id.clone());
        }
        latest.insert(id, record);
    }
    let mut installations = Vec::new();
    let mut removed = HashSet::new();
    for id in order {
        let (Some(record), Some(artifact)) = (latest.get(&id), artifacts.get(&id)) else {
            continue;
        };
        let dir = record
            .get("dir")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty());
        let active = record.get("deleted") != Some(&Value::Bool(true))
            && record.get("complete") == Some(&Value::Bool(true))
            && dir.is_some()
            && record
                .get("platform")
                .and_then(Value::as_str)
                .is_none_or(|p| p == "Windows");
        if !active {
            removed.insert(artifact.clone());
            continue;
        }
        let value = Value::Object(record.clone());
        installations.push(StoreInstall {
            artifact_id: artifact.clone(),
            install_location: dir.unwrap_or_default().to_string(),
            namespace: text(&value, "namespace"),
            item_id: text(&value, "itemId"),
            display_name: text(&value, "displayName"),
        });
    }
    (installations, removed)
}

/// `LauncherInstalled.dat`.
pub fn parse_launcher_installed(content: &str) -> Vec<StoreInstall> {
    let Ok(parsed) = serde_json::from_str::<Value>(strip_bom(content)) else {
        return Vec::new();
    };
    parsed
        .get("InstallationList")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|entry| {
                    Some(StoreInstall {
                        artifact_id: text(entry, "AppName")?,
                        install_location: text(entry, "InstallLocation")?,
                        namespace: text(entry, "NamespaceId"),
                        item_id: text(entry, "ItemId"),
                        display_name: text(entry, "DisplayName"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn small_file(file: &Path, max: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(file).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > max {
        return None;
    }
    std::fs::read_to_string(file).ok()
}

pub(crate) fn read_items(root: &Path, cancel: &Cancel) -> Vec<StoreInstall> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<_> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".item"))
        .collect();
    names.sort();
    let mut manifests = Vec::new();
    for name in names {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(manifest) = small_file(&root.join(name), EPIC_SESSION_MAX_FILE_BYTES)
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .as_ref()
            .and_then(parse_item)
        {
            manifests.push(manifest);
        }
    }
    manifests
}

/// The store's installs on this machine (Windows; empty elsewhere).
pub fn list(
    program_data: Option<&Path>,
    local_app_data: Option<&Path>,
    cancel: &Cancel,
) -> Vec<StoreInstall> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let program_data = program_data.filter(|p| p.is_absolute());
    let mut found: Vec<StoreInstall> = Vec::new();
    let add = |manifest: StoreInstall, found: &mut Vec<StoreInstall>| {
        if !found.iter().any(|f| f.artifact_id == manifest.artifact_id) {
            found.push(manifest);
        }
    };
    if let Some(root) = program_data {
        let manifests = root
            .join("Epic")
            .join("EpicGamesLauncher")
            .join("Data")
            .join("Manifests");
        for manifest in read_items(&manifests, cancel) {
            add(manifest, &mut found);
        }
    }
    let mut removed = HashSet::new();
    if let Some(local) = local_app_data.filter(|p| p.is_absolute())
        && let Some(content) = small_file(
            &local
                .join("com.epicgames.eglv2")
                .join("installations.jsonl"),
            INSTALLATION_LIST_MAX_BYTES,
        )
    {
        let (installations, gone) = parse_launcher_installations(&content);
        for manifest in installations {
            add(manifest, &mut found);
        }
        removed = gone;
    }
    if let Some(root) = program_data
        && !cancel.is_cancelled()
    {
        let skipped: HashSet<String> = found
            .iter()
            .map(|f| f.artifact_id.clone())
            .chain(removed)
            .collect();
        let file = root
            .join("Epic")
            .join("UnrealEngineLauncher")
            .join("LauncherInstalled.dat");
        if let Some(content) = small_file(&file, INSTALLATION_LIST_MAX_BYTES) {
            for manifest in parse_launcher_installed(&content) {
                if !skipped.contains(&manifest.artifact_id)
                    && Path::new(&manifest.install_location).is_dir()
                {
                    add(manifest, &mut found);
                }
            }
        }
    }
    found
}

/// Inventory the official launcher's installs for display, independently of
/// the authenticated import that enables Hydra's Epic launch and management.
pub fn reconcile_library(db: &Db, installations: &[StoreInstall]) -> (bool, Vec<String>) {
    let installed: HashMap<_, _> = installations
        .iter()
        .filter_map(|install| {
            if !install.installed() {
                return None;
            }
            let id = install.object_id()?;
            Some((keys::game("epic", &id), (id, install)))
        })
        .collect();
    library_actions::with_write_lock(|| {
        let Ok(records) = db.entries::<Map<String, Value>>(keys::GAMES) else {
            return (false, Vec::new());
        };
        let records: HashMap<_, _> = records.into_iter().collect();
        let mut changed = false;
        for (key, game) in &records {
            if game.get("epicStoreInstalled") == Some(&Value::Bool(true))
                && !installed.contains_key(key)
            {
                let mut game = game.clone();
                game.remove("epicStoreInstalled");
                changed |= db.put_in(keys::GAMES, key, &game).is_ok();
            }
        }
        let mut visible = Vec::new();
        for (key, (id, install)) in installed {
            let previous = records.get(&key);
            if previous.is_some_and(|row| row.get("isDeleted") == Some(&Value::Bool(true))) {
                continue;
            }
            if previous.is_none()
                && records.values().any(|game| {
                    game.get("isDeleted") != Some(&Value::Bool(true))
                        && game
                            .get("executablePath")
                            .and_then(Value::as_str)
                            .is_some_and(|exe| {
                                hydra_core::steam_apps::is_inside(
                                    Path::new(exe),
                                    Path::new(&install.install_location),
                                )
                            })
                })
            {
                continue;
            }
            let title = install
                .display_name
                .as_deref()
                .or_else(|| {
                    Path::new(&install.install_location)
                        .file_name()
                        .and_then(|name| name.to_str())
                })
                .unwrap_or(&install.artifact_id);
            let mut game = previous.cloned().unwrap_or_else(|| {
                json!({
                    "shop": "epic",
                    "objectId": id,
                    "title": title,
                    "remoteId": null,
                    "isDeleted": false,
                    "epicLocalDiscovery": true,
                    "playTimeInMilliseconds": 0,
                    "addedToLibraryAt": library_actions::now_iso(),
                })
                .as_object()
                .unwrap()
                .clone()
            });
            game.insert("epicStoreInstalled".into(), Value::Bool(true));
            game.insert("epicStoreTitle".into(), json!(title));
            if previous != Some(&game) {
                changed |= db.put_in(keys::GAMES, &key, &game).is_ok();
            }
            visible.push(id);
        }
        (changed, visible)
    })
}

/// Adopt owned, not yet installed games. `import` does the work
/// (DownloadService.import_store_installation).
pub fn import_all(
    installations: &[StoreInstall],
    games: &[Map<String, Value>],
    has_download: &dyn Fn(&str) -> bool,
    import: &dyn Fn(&str, &StoreInstall) -> crate::error::Result<()>,
    cancel: &Cancel,
) -> usize {
    let mut imported = 0;
    for store in installations {
        if cancel.is_cancelled() {
            break;
        }
        let (Some(namespace), Some(item)) = (store.namespace.as_deref(), store.item_id.as_deref())
        else {
            continue;
        };
        let object_id = format!("{namespace}:{item}");
        let Some(game) = games.iter().find(|g| {
            g.get("shop").and_then(Value::as_str) == Some("epic")
                && g.get("objectId").and_then(Value::as_str) == Some(object_id.as_str())
        }) else {
            continue;
        };
        if game.get("isDeleted").and_then(Value::as_bool) == Some(true)
            || game.get("hasActiveEpicImport").and_then(Value::as_bool) != Some(true)
            || game.get("epicInstallation").is_some_and(|i| !i.is_null())
            || has_download(&object_id)
        {
            continue;
        }
        match import(&object_id, store) {
            Ok(()) => imported += 1,
            Err(error) => log::warn!(
                "[epic] Epic Games Store installation was not imported ({object_id}): {}",
                error.code()
            ),
        }
    }
    imported
}

#[cfg(test)]
mod tests {
    use super::*;
    use hydra_core::library::{Collection, game_source, load_library};

    #[test]
    fn local_store_install_is_visible_without_an_epic_account() {
        let root = std::env::temp_dir().join(format!("hydra-epic-{}", uuid::Uuid::new_v4()));
        let install_dir = root.join("Installed Game");
        std::fs::create_dir_all(&install_dir).unwrap();
        let db = Db::open(root.join("db")).unwrap();
        let install = parse_item(&json!({
            "AppName": "artifact",
            "DisplayName": "Installed Game",
            "CatalogNamespace": "namespace",
            "CatalogItemId": "item",
            "InstallLocation": install_dir,
        }))
        .unwrap();

        assert_eq!(
            launch_uri(std::slice::from_ref(&install), "namespace:item").as_deref(),
            Some(
                "com.epicgames.launcher://apps/namespace%3Aitem%3Aartifact?action=launch&silent=true"
            ),
        );
        assert!(launch_uri(std::slice::from_ref(&install), "namespace:other").is_none());
        let mut unsafe_install = install.clone();
        unsafe_install.artifact_id = "artifact?injected=true".to_string();
        assert!(launch_uri(&[unsafe_install], "namespace:item").is_none());

        assert!(reconcile_library(&db, &[install.clone(), install.clone()]).0);
        assert!(!reconcile_library(&db, &[install]).0);
        let rows = load_library(&db, Collection::Visible, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title(), "Installed Game");
        assert_eq!(game_source(&rows[0]), "epic");
        assert!(rows[0].is_installed());
        assert_eq!(rows[0].is_playable(), cfg!(windows));
        assert!(
            hydra_core::library_sync::upload_candidates(&db.entries(keys::GAMES).unwrap())
                .is_empty()
        );

        assert!(reconcile_library(&db, &[]).0);
        assert!(
            load_library(&db, Collection::Visible, None)
                .unwrap()
                .is_empty()
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
