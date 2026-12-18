//! `schema.json` on a fresh data dir, written the way the TypeScript build leaves it once settled
//! (`src/schema-version.ts` plus every entry of `src/migrations.ts` applied). Without it the TypeScript
//! build reads a dir as pre-branch and deletes its hash files and `branch-tags.db`.
use serde::Serialize;
use std::path::Path;

pub const SCHEMA_VERSION: u32 = 4;

/// What the TypeScript build stamps into `last_written_by`.
const WRITTEN_BY: &str = "0.23.2";

/// Every migration id the TypeScript build knows, in its run order.
pub const MIGRATIONS: [&str; 11] = [
    "compact-tables-v0.23.2",
    "rename-env-vars-v0.29.0",
    "add-rerank-key-v0.29.1",
    "cleanup-zombie-jobs-v0.29.3",
    "init-config-v0.32.0",
    "add-e5-prompt-template-v0.37.0",
    "add-e5-max-input-tokens-v0.37.0",
    "reconcile-interrupted-jobs-v0.38.0",
    "upgrade-voyage-text-default-v0.36.0",
    "knowledge-metadata-columns-v0.41.0",
    "relabel-origin-branches-v0.43.0",
];

#[derive(Serialize)]
struct SchemaDoc<'a> {
    version: u32,
    migrations_applied: &'a [&'a str],
    last_written_by: &'a str,
}

/// The file's text, byte for byte as `JSON.stringify(doc, null, 2)` writes it.
pub fn starter_text() -> String {
    let doc = SchemaDoc { version: SCHEMA_VERSION, migrations_applied: &MIGRATIONS, last_written_by: WRITTEN_BY };
    serde_json::to_string_pretty(&doc).expect("plain struct serializes")
}

/// True when the dir holds state an older install would have left: then a missing `schema.json`
/// means a pre-branch store, which only a migration may stamp.
fn holds_old_state(dir: &Path) -> bool {
    let hashes = std::fs::read_dir(dir.join("hashes")).is_ok_and(|mut d| d.next().is_some());
    hashes || dir.join("branch-tags.db").exists() || dir.join("lancedb").exists()
}

/// What a command says when the data dir needs migrations this build doesn't carry.
pub const TOO_OLD: &str = "[scrybe] This data dir was last used by scrybe older than v0.43 and must be upgraded first: run `npx scrybe-cli@0.56 doctor` once, then try again.";

/// True when the dir was left by an install that predates the last migration: an old schema version,
/// a missing migration id, or old state with no `schema.json` at all. An unreadable file is let through.
pub fn too_old(dir: &Path) -> bool {
    let text = match std::fs::read_to_string(dir.join("schema.json")) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return holds_old_state(dir),
        Err(_) => return false,
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
    let Some(version) = doc["version"].as_u64() else { return false };
    if version < u64::from(SCHEMA_VERSION) {
        return true;
    }
    let applied: Vec<&str> = doc["migrations_applied"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
    MIGRATIONS.iter().any(|id| !applied.contains(id))
}

/// Write the starter `schema.json` when the dir has none and nothing else that would need migrating.
/// Returns whether it wrote. Failures are ignored: a read-only dir must not stop a command.
pub fn ensure_starter(dir: &Path) -> bool {
    let path = dir.join("schema.json");
    if path.exists() || holds_old_state(dir) {
        return false;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let tmp = dir.join(format!("schema.json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, starter_text()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    // A racing start writes the same bytes, so whichever rename lands last is fine.
    let ok = std::fs::rename(&tmp, &path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("scrybe-schema-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_starter_file_matches_what_the_typescript_build_settles_on() {
        let expected = "{\n  \"version\": 4,\n  \"migrations_applied\": [\n    \"compact-tables-v0.23.2\",\n    \"rename-env-vars-v0.29.0\",\n    \"add-rerank-key-v0.29.1\",\n    \"cleanup-zombie-jobs-v0.29.3\",\n    \"init-config-v0.32.0\",\n    \"add-e5-prompt-template-v0.37.0\",\n    \"add-e5-max-input-tokens-v0.37.0\",\n    \"reconcile-interrupted-jobs-v0.38.0\",\n    \"upgrade-voyage-text-default-v0.36.0\",\n    \"knowledge-metadata-columns-v0.41.0\",\n    \"relabel-origin-branches-v0.43.0\"\n  ],\n  \"last_written_by\": \"0.23.2\"\n}";
        assert_eq!(starter_text(), expected);
    }

    #[test]
    fn a_missing_dir_gets_the_file() {
        let d = scratch("missing");
        assert!(ensure_starter(&d));
        assert_eq!(std::fs::read_to_string(d.join("schema.json")).unwrap(), starter_text());
        assert!(!ensure_starter(&d), "a second start leaves it alone");
        let leftovers: Vec<_> = std::fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_existing_file_is_never_rewritten() {
        let d = scratch("existing");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("schema.json"), "{\"version\": 2}").unwrap();
        assert!(!ensure_starter(&d));
        assert_eq!(std::fs::read_to_string(d.join("schema.json")).unwrap(), "{\"version\": 2}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dir_with_old_state_and_no_file_is_left_for_a_migration() {
        for (name, make) in [
            ("hashes", &(|d: &Path| std::fs::create_dir_all(d.join("hashes")).and_then(|_| std::fs::write(d.join("hashes/p__s.json"), "{}"))) as &dyn Fn(&Path) -> std::io::Result<()>),
            ("tags", &|d: &Path| std::fs::write(d.join("branch-tags.db"), "")),
            ("lance", &|d: &Path| std::fs::create_dir_all(d.join("lancedb"))),
        ] {
            let d = scratch(name);
            std::fs::create_dir_all(&d).unwrap();
            make(&d).unwrap();
            assert!(!ensure_starter(&d), "{name}");
            assert!(!d.join("schema.json").exists(), "{name}");
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn only_a_dir_behind_the_last_migration_is_too_old() {
        let d = scratch("tooold");
        std::fs::create_dir_all(&d).unwrap();
        assert!(!too_old(&d), "empty dir");
        std::fs::create_dir_all(d.join("lancedb")).unwrap();
        assert!(too_old(&d), "old state, no file");
        std::fs::write(d.join("schema.json"), starter_text()).unwrap();
        assert!(!too_old(&d), "settled file");
        let mut extra: serde_json::Value = serde_json::from_str(&starter_text()).unwrap();
        extra["migrations_applied"].as_array_mut().unwrap().push("a-later-one".into());
        std::fs::write(d.join("schema.json"), extra.to_string()).unwrap();
        assert!(!too_old(&d), "an id this build doesn't know");
        let ten: Vec<&str> = MIGRATIONS[..10].to_vec();
        std::fs::write(d.join("schema.json"), serde_json::json!({ "version": 4, "migrations_applied": ten }).to_string()).unwrap();
        assert!(too_old(&d), "last migration missing");
        std::fs::write(d.join("schema.json"), serde_json::json!({ "version": 3, "migrations_applied": MIGRATIONS }).to_string()).unwrap();
        assert!(too_old(&d), "old version");
        std::fs::write(d.join("schema.json"), "{not json").unwrap();
        assert!(!too_old(&d), "unreadable file is let through");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_empty_hashes_dir_and_other_files_still_count_as_fresh() {
        let d = scratch("emptyhashes");
        std::fs::create_dir_all(d.join("hashes")).unwrap();
        std::fs::write(d.join(".env"), "X=1\n").unwrap();
        std::fs::write(d.join("config.json"), "{}").unwrap();
        assert!(ensure_starter(&d));
        let _ = std::fs::remove_dir_all(&d);
    }
}
