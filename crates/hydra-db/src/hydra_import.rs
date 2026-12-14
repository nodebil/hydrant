//! Hydrant's first run: a one-time copy of the installed Hydra's database.
//!
//! Hydra's own files are only read. The copy must not go on with what Hydra
//! is still doing, since both apps can run at once and write the same files.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::import::has_data;
use crate::local_storage::copy_dir_without_lock;
use crate::{Db, Error, Result, keys};

/// Copies `<hydra>/<db name>` to `<native>/<db name>` when Hydrant has no
/// database yet and Hydra has one. Returns whether it did.
pub fn copy_once(native_dir: &Path, hydra_dir: Option<&Path>, db_name: &str) -> Result<bool> {
    let target = native_dir.join(db_name);
    let source = hydra_dir.map(|dir| dir.join(db_name));
    let Some(source) = source.filter(|source| {
        source.join("CURRENT").exists()
            && !target.join("CURRENT").exists()
            && !has_data(&target)
            && *source != target
    }) else {
        return Ok(false);
    };
    // Renamed once it is complete, so a crash or a bad copy starts over.
    let staging = native_dir.join(format!("{db_name}.from-hydra"));
    copy_live(&source, &staging)?;
    let db = Db::open(&staging)?;
    let detached = detach(&db);
    drop(db);
    detached?;
    std::fs::rename(&staging, &target)
        .map_err(|error| Error(format!("{}: {error}", target.display())))?;
    log::info!("hydra-db: copied {} for Hydrant", source.display());
    Ok(true)
}

/// A running Hydra may replace its files halfway through the copy, which
/// shows as another set of names: copy again.
fn copy_live(source: &Path, staging: &Path) -> Result<()> {
    for _ in 0..5 {
        let _ = std::fs::remove_dir_all(staging);
        let before = file_names(source)?;
        let copied = copy_dir_without_lock(source, staging);
        if before == file_names(source)? {
            return copied;
        }
    }
    Err(Error("Hydra is busy. Close it and try again.".into()))
}

fn file_names(dir: &Path) -> Result<BTreeSet<OsString>> {
    std::fs::read_dir(dir)
        .and_then(|entries| entries.map(|entry| Ok(entry?.file_name())).collect())
        .map_err(|error| Error(format!("{}: {error}", dir.display())))
}

/// Downloads wait for the user, seeds stay with Hydra, and starting with the
/// system is asked for again.
fn detach(db: &Db) -> Result<()> {
    for (key, mut download) in db.entries::<Map<String, Value>>(keys::DOWNLOADS)? {
        let status = match download.get("status").and_then(Value::as_str) {
            Some("active") => Some("paused"),
            Some("seeding") => Some("complete"),
            _ => None,
        };
        if let Some(status) = status {
            download.insert("status".into(), json!(status));
        }
        for flag in ["queued", "shouldSeed", "awaitingDebrid", "debridAutoResume"] {
            if download.contains_key(flag) {
                download.insert(flag.into(), json!(false));
            }
        }
        db.put_in(keys::DOWNLOADS, &key, &download)?;
    }
    if let Some(mut preferences) = db.get::<Map<String, Value>>(keys::USER_PREFERENCES) {
        preferences.insert("runAtStartup".into(), json!(false));
        db.put(keys::USER_PREFERENCES, &preferences)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_a_running_hydra_once_and_detaches_it() {
        let root = std::env::temp_dir().join(format!("hydrant-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (hydra, hydrant) = (root.join("hydra"), root.join("hydrant"));

        assert!(!copy_once(&hydrant, Some(&hydra), "db").unwrap());

        // open for the whole test, as in a running Hydra
        let original = Db::open(hydra.join("db")).unwrap();
        let game = json!({"title": "Game"});
        let preferences = json!({"runAtStartup": true, "language": "pl"});
        let active = json!({"status": "active", "queued": true, "progress": 0.5});
        let seeding = json!({"status": "seeding", "shouldSeed": true});
        original.put_in(keys::GAMES, "steam:1", &game).unwrap();
        original.put(keys::USER_PREFERENCES, &preferences).unwrap();
        original.put_in(keys::DOWNLOADS, "a", &active).unwrap();
        original.put_in(keys::DOWNLOADS, "b", &seeding).unwrap();

        assert!(copy_once(&hydrant, Some(&hydra), "db").unwrap());
        let copy = Db::open(hydrant.join("db")).unwrap();
        let read = |db: &Db, list: &str, key: &str| db.get_in::<Value>(list, key).unwrap();
        assert_eq!(read(&copy, keys::GAMES, "steam:1"), game);
        assert_eq!(
            read(&copy, keys::DOWNLOADS, "a"),
            json!({"status": "paused", "queued": false, "progress": 0.5})
        );
        assert_eq!(
            read(&copy, keys::DOWNLOADS, "b"),
            json!({"status": "complete", "shouldSeed": false})
        );
        assert_eq!(
            copy.get::<Value>(keys::USER_PREFERENCES).unwrap(),
            json!({"runAtStartup": false, "language": "pl"})
        );
        // Hydra's own data is as it was, and nothing is copied twice
        assert_eq!(read(&original, keys::DOWNLOADS, "a"), active);
        assert_eq!(read(&original, keys::DOWNLOADS, "b"), seeding);
        assert!(!copy_once(&hydrant, Some(&hydra), "db").unwrap());

        drop((original, copy));
        std::fs::remove_file(hydrant.join("db").join("CURRENT")).unwrap();
        assert!(!copy_once(&hydrant, Some(&hydra), "db").unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }
}
