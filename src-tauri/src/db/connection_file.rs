//! Reads and writes the saved-connections file (`connections.json`).
//!
//! The file maps each connection id to its record, without passwords (those
//! live in the OS keychain). Three rules keep saved connections from being
//! lost:
//!
//! - A save writes a temporary file and swaps it in with one rename, so a
//!   crash or power cut mid-save leaves the old file whole.
//! - Before each save the previous file is copied to `connections.json.bak`.
//! - A file that cannot be parsed is never written over. It is renamed to
//!   `connections.json.unreadable-<seconds>` and the backup is restored in its
//!   place. Any other read error (permissions, for example) is reported and
//!   nothing is written.
//!
//! Every read and save goes to disk under one lock, so there is no in-memory
//! copy that could be written back over newer data.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::error::VeloxError;

pub type ConnectionEntries = Map<String, Value>;

const BACKUP_SUFFIX: &str = "bak";
const UNREADABLE_SUFFIX: &str = "unreadable";

static FILE_LOCK: Mutex<()> = Mutex::new(());

/// Returns the saved connections, keyed by connection id.
pub fn read_connection_entries(path: &Path) -> Result<ConnectionEntries, VeloxError> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(load(path)?.entries)
}

/// Loads the saved connections, lets `change` edit them, then saves the
/// result. Nothing is saved if `change` returns an error.
pub fn update_connection_entries<T>(
    path: &Path,
    change: impl FnOnce(&mut ConnectionEntries) -> Result<T, VeloxError>,
) -> Result<T, VeloxError> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Loaded { mut entries, bytes } = load(path)?;
    let result = change(&mut entries)?;
    if let Some(previous) = bytes {
        replace_file(&sibling(path, BACKUP_SUFFIX), &previous)?;
    }
    replace_file(path, &serde_json::to_vec_pretty(&entries)?)?;
    Ok(result)
}

struct Loaded {
    entries: ConnectionEntries,
    /// The file as read, when there was one: it becomes the backup on save.
    bytes: Option<Vec<u8>>,
}

fn load(path: &Path) -> Result<Loaded, VeloxError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Loaded { entries: ConnectionEntries::new(), bytes: None });
        }
        Err(error) => {
            return Err(VeloxError::Internal(format!(
                "Could not read saved connections at {}: {error}",
                path.display()
            )));
        }
    };

    match parse(&bytes) {
        Ok(entries) => Ok(Loaded { entries, bytes: Some(bytes) }),
        Err(error) => recover_unreadable(path, &error),
    }
}

/// Moves an unparseable file aside and restores the backup, if one parses.
fn recover_unreadable(path: &Path, error: &str) -> Result<Loaded, VeloxError> {
    let kept = unused_sibling(path, &format!("{UNREADABLE_SUFFIX}-{}", crate::models::timestamp_string()));
    fs::rename(path, &kept).map_err(|rename_error| {
        VeloxError::Internal(format!(
            "Saved connections at {} could not be read ({error}) or moved aside ({rename_error}).",
            path.display()
        ))
    })?;
    log::error!(
        "Saved connections at {} could not be read ({error}); kept it as {}.",
        path.display(),
        kept.display()
    );

    let backup = sibling(path, BACKUP_SUFFIX);
    let restored = fs::read(&backup)
        .ok()
        .and_then(|bytes| parse(&bytes).ok().map(|entries| (bytes, entries)));
    match restored {
        Some((bytes, entries)) => {
            replace_file(path, &bytes)?;
            log::warn!("Restored {} saved connections from {}.", entries.len(), backup.display());
            Ok(Loaded { entries, bytes: Some(bytes) })
        }
        None => Ok(Loaded { entries: ConnectionEntries::new(), bytes: None }),
    }
}

fn parse(bytes: &[u8]) -> Result<ConnectionEntries, String> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(entries)) => Ok(entries),
        Ok(_) => Err("expected a JSON object".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Writes `bytes` to a temporary file next to `path`, then renames it over
/// `path`, so readers see the old file or the new one and never a mix.
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("connections path has no parent directory"))?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("connections.json");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Like `sibling`, but adds a counter if that name is taken, so one kept
/// file never replaces another.
fn unused_sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut candidate = sibling(path, suffix);
    let mut counter = 1;
    while candidate.exists() {
        candidate = sibling(path, &format!("{suffix}-{counter}"));
        counter += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_path() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("veloxdb-connections-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("connections.json")
    }

    fn insert(path: &Path, id: &str) {
        update_connection_entries(path, |entries| {
            entries.insert(id.to_string(), json!({ "id": id }));
            Ok(())
        })
        .unwrap();
    }

    fn ids(entries: &ConnectionEntries) -> Vec<&str> {
        entries.keys().map(String::as_str).collect()
    }

    fn files_starting_with(path: &Path, prefix: &str) -> Vec<PathBuf> {
        fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(prefix))
            .collect()
    }

    #[test]
    fn missing_file_reads_as_no_connections() {
        let path = temp_path();
        assert!(read_connection_entries(&path).unwrap().is_empty());
    }

    #[test]
    fn saves_and_reads_back() {
        let path = temp_path();
        insert(&path, "a");
        insert(&path, "b");
        assert_eq!(ids(&read_connection_entries(&path).unwrap()), ["a", "b"]);
        assert!(files_starting_with(&path, ".connections.json").is_empty(), "temp file left behind");
    }

    #[test]
    fn keeps_the_previous_file_as_backup() {
        let path = temp_path();
        insert(&path, "a");
        insert(&path, "b");
        let backup: Value = serde_json::from_slice(&fs::read(sibling(&path, "bak")).unwrap()).unwrap();
        assert_eq!(backup, json!({ "a": { "id": "a" } }));
    }

    #[test]
    fn failed_change_saves_nothing() {
        let path = temp_path();
        insert(&path, "a");
        let before = fs::read(&path).unwrap();
        let result: Result<(), VeloxError> = update_connection_entries(&path, |entries| {
            entries.clear();
            Err(VeloxError::Validation("no".to_string()))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn half_written_file_is_kept_and_backup_restored() {
        let path = temp_path();
        insert(&path, "a");
        insert(&path, "b");
        fs::write(&path, br#"{"a": {"id": "a"}, "b": {"i"#).unwrap();

        assert_eq!(ids(&read_connection_entries(&path).unwrap()), ["a"]);
        assert_eq!(ids(&parse(&fs::read(&path).unwrap()).unwrap()), ["a"], "backup not put back");
        let kept = files_starting_with(&path, "connections.json.unreadable-");
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(&kept[0]).unwrap(), br#"{"a": {"id": "a"}, "b": {"i"#);
    }

    #[test]
    fn unreadable_file_without_backup_is_never_overwritten() {
        let path = temp_path();
        fs::write(&path, b"[1, 2").unwrap();

        insert(&path, "new");

        assert_eq!(ids(&read_connection_entries(&path).unwrap()), ["new"]);
        let kept = files_starting_with(&path, "connections.json.unreadable-");
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read(&kept[0]).unwrap(), b"[1, 2");
    }

    #[test]
    fn each_unreadable_file_is_kept_separately() {
        let path = temp_path();
        fs::write(&path, b"first").unwrap();
        read_connection_entries(&path).unwrap();
        fs::write(&path, b"second").unwrap();
        read_connection_entries(&path).unwrap();

        let mut kept: Vec<Vec<u8>> = files_starting_with(&path, "connections.json.unreadable-")
            .iter()
            .map(|p| fs::read(p).unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, [b"first".to_vec(), b"second".to_vec()]);
    }

    #[test]
    fn json_that_is_not_an_object_is_unreadable() {
        let path = temp_path();
        fs::write(&path, b"[]").unwrap();
        assert!(read_connection_entries(&path).unwrap().is_empty());
        assert_eq!(files_starting_with(&path, "connections.json.unreadable-").len(), 1);
    }

    #[test]
    fn read_error_is_reported_and_nothing_written() {
        let path = temp_path();
        // A folder where the file should be fails to read on every platform.
        fs::create_dir_all(&path).unwrap();

        assert!(read_connection_entries(&path).is_err());
        let result = update_connection_entries(&path, |entries| {
            entries.insert("a".to_string(), json!({}));
            Ok(())
        });
        assert!(result.is_err());
        assert!(path.is_dir());
        assert!(!sibling(&path, "bak").exists());
    }

    #[test]
    fn reads_files_written_by_the_old_store() {
        let path = temp_path();
        fs::write(&path, "{\n  \"a\": {\n    \"id\": \"a\",\n    \"name\": \"Prod\"\n  }\n}").unwrap();
        insert(&path, "b");
        let entries = read_connection_entries(&path).unwrap();
        assert_eq!(ids(&entries), ["a", "b"]);
        assert_eq!(entries["a"]["name"], "Prod");
    }
}
