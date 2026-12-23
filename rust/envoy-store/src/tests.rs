use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime};

use tempfile::{tempdir, TempDir};

use crate::refusal::{self, Refusal};
use crate::{
    EntryKey, EntryState, Health, LongPaths, Observer, Outcome, PathCap, PrunePolicy, Quiet, Store,
    StoreError, STORE_FORMAT,
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn key(version: &str) -> EntryKey {
    EntryKey::new("ext", "python", version).expect("test key is valid")
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().expect("file has a parent")).expect("parent is created");
    fs::write(path, contents).expect("file is written");
}

/// A small bundle: four files, 14 bytes, plus an empty directory.
fn make_source(parent: &Path) -> PathBuf {
    let source = parent.join("source");
    write(&source.join(".bundle"), "{}");
    write(&source.join(".envoy/commands.json"), "{}");
    write(&source.join("lib/a/one.py"), "one");
    write(&source.join("lib/a/b/two.py"), "two two");
    fs::create_dir_all(source.join("empty/dir")).expect("empty directory is created");
    source
}

struct Fixture {
    _temp: TempDir,
    store: Store,
    source: PathBuf,
}

fn fixture() -> Fixture {
    let temp = tempdir().expect("tempdir is created");
    let store = Store::open(temp.path().join("store")).expect("store opens");
    let source = make_source(temp.path());
    Fixture {
        _temp: temp,
        store,
        source,
    }
}

/// Counts the events a fill reports.
#[derive(Default)]
struct Counting {
    started: AtomicU32,
    waited: AtomicU32,
}

impl Observer for Counting {
    fn waiting(&self, _key: &EntryKey) {
        self.waited.fetch_add(1, Ordering::SeqCst);
    }

    fn started(&self, _key: &EntryKey, _files: u64, _bytes: u64) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }
}

/// Backdate an entry's last-used stamp.
fn set_last_used(entry: &Path, age: Duration) {
    let stamp = entry.join(".store").join("last-used");
    File::options()
        .write(true)
        .open(stamp)
        .expect("stamp opens")
        .set_modified(SystemTime::now() - age)
        .expect("stamp is backdated");
}

fn read_tree(root: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).expect("directory reads") {
            let path = entry.expect("entry reads").path();
            let relative = path
                .strip_prefix(root)
                .expect("path is under root")
                .to_string_lossy()
                .replace('\\', "/");
            if relative.starts_with(".store") {
                continue;
            }
            if path.is_dir() {
                found.push((format!("{relative}/"), String::new()));
                pending.push(path);
            } else {
                found.push((relative, fs::read_to_string(&path).unwrap_or_default()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn ensure_copies_a_bundle_into_the_store() {
    let fixture = fixture();
    let key = key("3.11.9-envoy.2");

    let ensured = fixture
        .store
        .ensure(&key, &fixture.source, &Quiet)
        .expect("ensure fills");

    assert_eq!(ensured.path, fixture.store.entry_path(&key));
    match ensured.outcome {
        Outcome::Filled { files, bytes, .. } => assert_eq!((files, bytes), (4, 14)),
        Outcome::Hit => panic!("a first ensure must fill"),
    }
    assert_eq!(read_tree(&ensured.path), read_tree(&fixture.source));

    let state = fixture.store.lookup(&key).expect("entry is cached");
    assert!(state.complete);
    assert_eq!(state.format, STORE_FORMAT);
    assert_eq!((state.files, state.bytes), (4, 14));
}

#[test]
fn fresh_store_initialization_waits_for_another_initializer() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("store");
    let lock = crate::lock::LockFile::open(&root.join("locks").join(".initialize.lock")).unwrap();
    assert!(lock.try_exclusive().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            sender.send(Store::open(&root)).unwrap();
        });
        let waited = receiver.recv_timeout(Duration::from_millis(200)).is_err();
        let marker_absent = !root.join("store.json").exists();
        lock.unlock().unwrap();
        assert!(waited);
        assert!(marker_absent);
        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("store initialization finishes")
            .expect("store opens");
    });
}

#[test]
fn fresh_store_initialization_rechecks_the_existing_marker_after_waiting() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("store");
    let lock = crate::lock::LockFile::open(&root.join("locks").join(".initialize.lock")).unwrap();
    assert!(lock.try_exclusive().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            sender.send(Store::open(&root)).unwrap();
        });
        let waited = receiver.recv_timeout(Duration::from_millis(200)).is_err();
        let marker = r#"{"format":1,"created_by":"old"}"#;
        fs::write(root.join("store.json"), marker).unwrap();
        lock.unlock().unwrap();
        assert!(waited);
        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(10)).unwrap(),
            Err(StoreError::UpgradeRequired { .. })
        ));
        assert_eq!(fs::read_to_string(root.join("store.json")).unwrap(), marker);
    });
}

#[test]
fn nested_ids_are_listed_verified_and_pruned_at_their_direct_paths() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:python:tools", "3.11.9-envoy.2").unwrap();
    let ensured = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    assert_eq!(
        ensured.path,
        fixture
            .store
            .root()
            .join("bundles")
            .join("envoy")
            .join("ext")
            .join("python")
            .join("tools")
            .join("v3.11.9-envoy.2")
    );
    drop(ensured);
    let entries = fixture.store.list();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].key, key);
    let verdicts = fixture.store.verify();
    assert_eq!(verdicts.len(), 1);
    assert_eq!(verdicts[0].health, Health::Intact);
    assert_eq!(fixture.store.clear().removed, vec![key]);
}

#[test]
fn prefix_collisions_never_replace_existing_entries() {
    for nested_first in [false, true] {
        let fixture = fixture();
        let parent = EntryKey::new("envoy", "ext", "v1").unwrap();
        let nested = EntryKey::new("envoy", "ext:v1", "v2").unwrap();
        let (first, second) = if nested_first {
            (&nested, &parent)
        } else {
            (&parent, &nested)
        };
        let first_copy = fixture
            .store
            .ensure(first, &fixture.source, &Quiet)
            .unwrap();
        let first_path = first_copy.path.clone();
        drop(first_copy);
        assert!(fixture
            .store
            .ensure(second, &fixture.source, &Quiet)
            .is_err());
        assert_eq!(read_tree(&first_path), read_tree(&fixture.source));
        assert!(fixture.store.lookup(first).is_some());
    }
}

#[test]
fn concurrent_prefix_collisions_leave_exactly_one_complete_entry() {
    let fixture = fixture();
    let parent = EntryKey::new("envoy", "ext", "v1").unwrap();
    let nested = EntryKey::new("envoy", "ext:v1", "v2").unwrap();
    let barrier = Barrier::new(2);
    let outcomes = thread::scope(|scope| {
        let handles: Vec<_> = [&parent, &nested]
            .into_iter()
            .map(|key| {
                let barrier = &barrier;
                let fixture = &fixture;
                scope.spawn(move || {
                    let store = Store::open(fixture.store.root()).unwrap();
                    barrier.wait();
                    store
                        .ensure(key, &fixture.source, &Quiet)
                        .map(|entry| entry.path)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(result, Err(StoreError::CachePathConflict { .. })))
            .count(),
        1
    );
    let entries = fixture.store.list();
    assert_eq!(entries.len(), 1);
    assert_eq!(read_tree(&entries[0].path), read_tree(&fixture.source));
}

#[test]
fn entries_with_different_parent_case_remain_listable_and_removable() {
    let fixture = fixture();
    let first = EntryKey::new("Envoy", "Ext", "v1").unwrap();
    let second = EntryKey::new("envoy", "ext", "v2").unwrap();
    drop(
        fixture
            .store
            .ensure(&first, &fixture.source, &Quiet)
            .unwrap(),
    );
    if !fixture.store.entry_path(&second).parent().unwrap().is_dir() {
        return;
    }
    drop(
        fixture
            .store
            .ensure(&second, &fixture.source, &Quiet)
            .unwrap(),
    );

    let entries = fixture.store.list();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.usable()));
    assert!(entries.iter().any(|entry| entry.key == second));
    assert!(fixture
        .store
        .verify()
        .iter()
        .all(|entry| entry.health == Health::Intact));
    assert_eq!(fixture.store.clear().removed.len(), 2);
}

#[test]
fn case_colliding_keys_do_not_replace_the_first_entry() {
    let fixture = fixture();
    let first = EntryKey::new("Envoy", "Ext", "v1").unwrap();
    let second = EntryKey::new("envoy", "ext", "v1").unwrap();
    let entry = fixture
        .store
        .ensure(&first, &fixture.source, &Quiet)
        .unwrap();
    let path = entry.path.clone();
    drop(entry);
    if !fixture.store.entry_path(&second).exists() {
        return;
    }

    assert!(matches!(
        fixture.store.ensure(&second, &fixture.source, &Quiet),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert_eq!(read_tree(&path), read_tree(&fixture.source));
    assert!(fixture.store.lookup(&first).is_some());
}

#[test]
fn nested_groups_allow_case_variants_with_distinct_version_directories() {
    let fixture = fixture();
    let first = EntryKey::new("Envoy", "Ext:Python", "v1").unwrap();
    let second = EntryKey::new("envoy", "ext:python", "v2").unwrap();
    drop(
        fixture
            .store
            .ensure(&first, &fixture.source, &Quiet)
            .unwrap(),
    );
    if !fixture.store.entry_path(&second).parent().unwrap().exists() {
        return;
    }

    drop(
        fixture
            .store
            .ensure(&second, &fixture.source, &Quiet)
            .unwrap(),
    );
    let entries = fixture.store.list();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.usable()));
    assert_eq!(fixture.store.clear().removed.len(), 2);
}

#[test]
fn damaged_state_does_not_allow_a_case_colliding_entry_to_replace_it() {
    let fixture = fixture();
    let first = EntryKey::new("Envoy", "Ext", "v1").unwrap();
    let second = EntryKey::new("envoy", "ext", "v1").unwrap();
    let entry = fixture
        .store
        .ensure(&first, &fixture.source, &Quiet)
        .unwrap();
    let path = entry.path.clone();
    drop(entry);
    if !fixture.store.entry_path(&second).exists() {
        return;
    }
    fs::write(path.join(".store").join("state.json"), "damaged").unwrap();
    let original = read_tree(&path);

    assert!(matches!(
        fixture.store.ensure(&second, &fixture.source, &Quiet),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert_eq!(read_tree(&path), original);
}

#[test]
fn missing_identity_metadata_does_not_allow_a_colliding_entry_to_replace_it() {
    let fixture = fixture();
    let first = EntryKey::new("Envoy", "Ext", "v1").unwrap();
    let second = EntryKey::new("envoy", "ext", "v1").unwrap();
    let entry = fixture
        .store
        .ensure(&first, &fixture.source, &Quiet)
        .unwrap();
    let path = entry.path.clone();
    drop(entry);
    if !fixture.store.entry_path(&second).exists() {
        return;
    }
    fs::remove_dir_all(path.join(".store")).unwrap();
    let original = read_tree(&path);

    assert!(matches!(
        fixture.store.ensure(&second, &fixture.source, &Quiet),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert_eq!(read_tree(&path), original);
}

#[test]
fn damaged_group_metadata_never_causes_nested_cache_deletion() {
    let fixture = fixture();
    let nested = EntryKey::new("envoy", "ext:v1", "v2").unwrap();
    let entry = fixture
        .store
        .ensure(&nested, &fixture.source, &Quiet)
        .unwrap();
    let path = entry.path.clone();
    drop(entry);
    let group = path.parent().unwrap();
    fs::remove_file(group.join(".store").join("group")).unwrap();
    let parent = EntryKey::new("envoy", "ext", "v1").unwrap();

    assert!(fixture
        .store
        .ensure(&parent, &fixture.source, &Quiet)
        .is_err());
    fixture.store.clear();
    assert_eq!(read_tree(&path), read_tree(&fixture.source));
}

#[test]
fn stray_group_marker_cannot_make_clear_remove_a_leased_entrys_contents() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext", "v1").unwrap();
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    fs::write(entry.path.join(".store").join("group"), "envoy:ext:v1").unwrap();
    let original = read_tree(&entry.path);
    let nested = EntryKey::new("envoy", "ext:v1:lib", "v2").unwrap();

    assert!(matches!(
        fixture.store.ensure(&nested, &fixture.source, &Quiet),
        Err(StoreError::CachePathConflict { .. })
    ));
    fixture.store.clear();

    assert_eq!(read_tree(&entry.path), original);
    assert!(fixture.store.list().iter().any(|info| info.key == key));
    let path = entry.path.clone();
    drop(entry);
    fixture.store.clear();
    assert_eq!(read_tree(&path), original);
}

fn newer_entry_with_group_marker_is_not_removed(make_marker: impl FnOnce(&Path)) {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let path = entry.path.clone();
    drop(entry);
    let state_path = path.join(".store").join("state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["format"] = serde_json::json!(STORE_FORMAT + 1);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    make_marker(&path.join(".store").join("group"));

    let entries = fixture.store.list();
    assert_eq!(entries[0].state.as_ref().unwrap().format, STORE_FORMAT + 1);
    assert!(fixture.store.clear().removed.is_empty());
    assert!(path.exists());
}

#[test]
fn newer_entry_with_group_directory_is_not_removed() {
    newer_entry_with_group_marker_is_not_removed(|path| fs::create_dir(path).unwrap());
}

#[cfg(unix)]
#[test]
fn newer_entry_with_dangling_group_link_is_not_removed() {
    newer_entry_with_group_marker_is_not_removed(|path| {
        std::os::unix::fs::symlink("missing", path).unwrap();
    });
}

#[test]
fn interrupted_group_staging_does_not_block_a_later_fill() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:python:tools", "v1").unwrap();
    let orphan = fixture.store.stage_group("envoy:ext:python").unwrap();
    let group = fixture
        .store
        .root()
        .join("bundles")
        .join("envoy")
        .join("ext")
        .join("python");
    assert!(!group.exists(), "staging must not publish the group");

    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    assert_eq!(read_tree(&entry.path), read_tree(&fixture.source));
    assert_eq!(
        fs::read_to_string(group.join(".store").join("group")).unwrap(),
        "envoy:ext:python"
    );
    assert!(
        orphan.exists(),
        "a recent interrupted staging is not reused"
    );
}

#[test]
fn clearing_nested_entries_frees_their_group_paths_for_other_versions() {
    let fixture = fixture();
    let nested = EntryKey::new("envoy", "ext:v1", "v2").unwrap();
    let parent = EntryKey::new("envoy", "ext", "v1").unwrap();
    drop(
        fixture
            .store
            .ensure(&nested, &fixture.source, &Quiet)
            .unwrap(),
    );
    assert_eq!(fixture.store.clear().removed, vec![nested]);
    assert!(fixture
        .store
        .ensure(&parent, &fixture.source, &Quiet)
        .is_ok());
}

#[test]
fn ensure_reuses_a_cached_entry_without_reading_the_source() {
    let fixture = fixture();
    let key = key("1.0.0");
    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());

    fs::remove_dir_all(&fixture.source).expect("source is removed");
    let again = fixture
        .store
        .ensure(&key, &fixture.source, &Quiet)
        .expect("a cached entry needs no source");

    assert_eq!(again.outcome, Outcome::Hit);
}

#[test]
fn development_cache_requires_source_and_refuses_refresh_while_in_use() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(
        &fixture.source.join(".bundle"),
        r#"{"version":"dev","published":"first"}"#,
    );
    write(&fixture.source.join("lib/a/one.py"), "old");
    let first = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::read_to_string(first.path.join("lib/a/one.py")).unwrap(),
        "old"
    );
    let same = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(same.outcome, Outcome::Hit);
    drop(same);
    write(&fixture.source.join("lib/a/one.py"), "new");
    assert!(matches!(
        fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(())),
        Err(StoreError::MutableInUse { .. })
    ));
    drop(first);
    let refreshed = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::read_to_string(refreshed.path.join("lib/a/one.py")).unwrap(),
        "new"
    );
    drop(refreshed);
    write(
        &fixture.source.join(".bundle"),
        r#"{"version":"dev","published":"second"}"#,
    );
    let republished = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert!(matches!(republished.outcome, Outcome::Filled { .. }));
    drop(republished);
    fs::remove_dir_all(&fixture.source).unwrap();
    assert!(fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .is_err());
}

#[test]
fn damaged_development_entry_with_a_lease_fails_without_waiting() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let held = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    fs::write(held.path.join(".store").join("state.json"), "invalid").unwrap();
    write(&fixture.source.join("changed.txt"), "new");
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let store = fixture.store.clone();
        let source = &fixture.source;
        let key = &key;
        scope.spawn(move || {
            sender
                .send(store.ensure_development(key, source, &Quiet, &|_| Ok(())))
                .unwrap();
        });
        let result = receiver.recv_timeout(Duration::from_secs(5));
        drop(held);
        assert!(matches!(result, Ok(Err(StoreError::MutableInUse { .. }))));
    });
}

#[test]
fn development_fill_rechecks_a_previous_path_length_refusal() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let long = fixture.source.join("x".repeat(90));
    write(&long, "payload");
    let cap = fixture.store.entry_path(&key).as_os_str().len() + 45;
    let store = fixture
        .store
        .clone()
        .with_long_paths(LongPaths::On)
        .with_path_cap(PathCap::Limit(cap));
    assert!(matches!(
        store.ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(())),
        Err(StoreError::PathTooLong { .. })
    ));
    fs::remove_file(long).unwrap();
    let entry = store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .expect("shortening a development publish allows caching");
    assert!(matches!(entry.outcome, Outcome::Filled { .. }));
    assert!(store.refusal(&key).is_none());
}

#[test]
fn development_refresh_preserves_the_keep_marker() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let first = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    write(&first.path.join(".store").join("keep"), "protected");
    drop(first);
    write(&fixture.source.join("changed.txt"), "new");
    let refreshed = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::read_to_string(refreshed.path.join(".store").join("keep")).unwrap(),
        "protected"
    );
    drop(refreshed);
    assert!(fixture
        .store
        .prune(&PrunePolicy::idle_for(Duration::ZERO))
        .removed
        .is_empty());
}

#[test]
fn nested_refusal_records_are_listed_and_removed_by_clear() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:python:tools", "1.0").unwrap();
    let cap = fixture.store.entry_path(&key).as_os_str().len() + 1;
    let store = fixture
        .store
        .clone()
        .with_long_paths(LongPaths::On)
        .with_path_cap(PathCap::Limit(cap));
    assert!(matches!(
        store.ensure(&key, &fixture.source, &Quiet),
        Err(StoreError::PathTooLong { .. })
    ));
    assert_eq!(store.refusals().len(), 1);
    assert_eq!(store.refusals()[0].0, key);
    store.clear();
    assert!(store.refusals().is_empty());
}

#[test]
fn development_source_version_change_reports_the_actual_cause() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"1.0"}"#);
    let error = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap_err();
    assert!(matches!(
        error,
        StoreError::MutableSourceVersionChanged { .. }
    ));
    assert!(error.to_string().contains("no longer declares version dev"));
}

#[test]
fn development_hit_fails_if_source_changes_during_validation() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    drop(
        fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
            .unwrap(),
    );
    let calls = AtomicU32::new(0);
    let changed = fixture.source.join("lib").join("a").join("one.py");
    let error = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                fs::write(&changed, "new")?;
                File::options()
                    .write(true)
                    .open(&changed)?
                    .set_modified(SystemTime::now() + Duration::from_secs(2))?;
            }
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(error, StoreError::MutableSourceChanged { .. }));
    assert_eq!(
        fs::read_to_string(fixture.store.entry_path(&key).join("lib/a/one.py")).unwrap(),
        "one"
    );
}

#[cfg(unix)]
#[test]
fn development_fingerprinting_refuses_special_files() {
    use std::os::unix::net::UnixListener;

    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let _socket = UnixListener::bind(fixture.source.join("socket")).unwrap();
    let error = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap_err();
    assert!(error.to_string().contains("not a regular file"));
}

#[test]
fn development_refresh_refuses_another_process_lease() {
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    const CHILD_ROOT: &str = "ENVOY_TEST_DEV_LEASE_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        let store = Store::open(root.join("store")).unwrap();
        let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
        let _entry = store
            .ensure_development(&key, &root.join("source"), &Quiet, &|_| Ok(()))
            .unwrap();
        fs::write(root.join("ready"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("release").exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not release the lease"
            );
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let fixture = fixture();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::development_refresh_refuses_another_process_lease",
        ])
        .env(CHILD_ROOT, fixture._temp.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fixture._temp.path().join("ready").exists() {
        assert!(Instant::now() < deadline, "child did not acquire the lease");
        assert!(child.0.try_wait().unwrap().is_none(), "child exited early");
        thread::sleep(Duration::from_millis(20));
    }

    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join("lib/a/one.py"), "new");
    assert!(matches!(
        fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(())),
        Err(StoreError::MutableInUse { .. })
    ));
    fs::write(fixture._temp.path().join("release"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success(), "lease holder failed: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "lease holder did not exit");
        thread::sleep(Duration::from_millis(20));
    }
    let refreshed = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::read_to_string(refreshed.path.join("lib/a/one.py")).unwrap(),
        "new"
    );
}

#[test]
fn concurrent_development_refreshes_reuse_the_new_entry() {
    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    drop(
        fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
            .unwrap(),
    );
    for round in 0..8 {
        write(
            &fixture.source.join("changed.txt"),
            &format!("round {round}"),
        );
        let barrier = Barrier::new(2);
        let entries = thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let fixture = &fixture;
                    let key = &key;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let store = Store::open(fixture.store.root()).unwrap();
                        barrier.wait();
                        store.ensure_development(key, &fixture.source, &Quiet, &|_| Ok(()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap().expect("concurrent launch succeeds"))
                .collect::<Vec<_>>()
        });
        assert!(entries.iter().all(|entry| {
            fs::read_to_string(entry.path.join("changed.txt")).unwrap() == format!("round {round}")
        }));
    }
}

#[test]
fn development_source_changing_during_copy_does_not_replace_cached_entry() {
    struct ChangeSource(PathBuf);
    impl Observer for ChangeSource {
        fn started(&self, _key: &EntryKey, _files: u64, _bytes: u64) {
            fs::write(&self.0, "race").unwrap();
        }
    }

    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let file = fixture.source.join("lib/a/one.py");
    write(&file, "old!");
    let first = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    let cached = first.path.clone();
    drop(first);
    write(&file, "next");

    assert!(matches!(
        fixture
            .store
            .ensure_development(&key, &fixture.source, &ChangeSource(file), &|_| Ok(())),
        Err(StoreError::MutableSourceChanged { .. })
    ));
    assert_eq!(
        fs::read_to_string(cached.join("lib/a/one.py")).unwrap(),
        "old!"
    );
}

#[cfg(unix)]
#[test]
fn development_links_into_excluded_store_metadata_are_refused() {
    use std::os::unix::fs::symlink;

    for kind in ["direct", "missing", "indirect", "symlinked"] {
        let fixture = fixture();
        let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
        write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
        let cached = fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
            .unwrap();
        let path = cached.path.clone();
        drop(cached);

        let metadata = fixture.source.join(".store");
        if kind == "symlinked" {
            fs::create_dir(fixture.source.join("metadata")).unwrap();
            symlink("metadata", &metadata).unwrap();
        } else {
            fs::create_dir(&metadata).unwrap();
        }
        write(&metadata.join("payload"), "excluded");
        let target = match kind {
            "direct" | "symlinked" => PathBuf::from(".store").join("payload"),
            "missing" => PathBuf::from(".store").join("missing"),
            "indirect" => {
                symlink(".store", fixture.source.join("alias")).unwrap();
                PathBuf::from("alias").join("payload")
            }
            _ => unreachable!(),
        };
        symlink(target, fixture.source.join("link")).unwrap();

        assert!(
            fixture
                .store
                .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
                .is_err(),
            "excluded {kind} link must fail"
        );
        assert!(fixture.store.lookup(&key).is_some());
        assert_eq!(
            fs::read_to_string(path.join("lib/a/one.py")).unwrap(),
            "one"
        );
    }
}

#[cfg(unix)]
#[test]
fn development_symlink_changes_refresh_the_entry() {
    use std::os::unix::fs::symlink;

    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    let link = fixture.source.join("link");
    symlink("first", &link).unwrap();
    let first = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::read_link(first.path.join("link")).unwrap(),
        Path::new("first")
    );
    drop(first);
    fs::remove_file(&link).unwrap();
    symlink("second", &link).unwrap();
    let refreshed = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert!(matches!(refreshed.outcome, Outcome::Filled { .. }));
    assert_eq!(
        fs::read_link(refreshed.path.join("link")).unwrap(),
        Path::new("second")
    );
}

#[cfg(unix)]
#[test]
fn development_refresh_preserves_directory_permissions_and_detects_changes() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    fs::set_permissions(&fixture.source, fs::Permissions::from_mode(0o700)).unwrap();
    let source_dir = fixture.source.join("lib").join("a");
    fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let first = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::metadata(&first.path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(first.path.join("lib").join("a"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    drop(first);
    fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o550)).unwrap();
    let refreshed = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert!(matches!(refreshed.outcome, Outcome::Filled { .. }));
    assert_eq!(
        fs::metadata(refreshed.path.join("lib").join("a"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o550
    );
    drop(refreshed);
    assert_eq!(fixture.store.clear().removed, vec![key]);
    let trash = fixture.store.root().join(".trash");
    assert_eq!(fs::read_dir(trash).unwrap().count(), 0);
    fs::set_permissions(source_dir, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn read_only_source_root_remains_cacheable_and_removable() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture();
    let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
    write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
    fs::set_permissions(&fixture.source, fs::Permissions::from_mode(0o555)).unwrap();
    let entry = fixture
        .store
        .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
        .unwrap();
    assert_eq!(
        fs::metadata(&entry.path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    drop(entry);
    assert_eq!(fixture.store.clear().removed, vec![key]);
    fs::set_permissions(&fixture.source, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn development_links_that_resolve_outside_the_bundle_are_refused() {
    use std::os::unix::fs::symlink;

    for kind in ["relative", "absolute", "indirect", "unresolved"] {
        let fixture = fixture();
        let key = EntryKey::new("envoy", "ext:tool", "dev").unwrap();
        write(&fixture.source.join(".bundle"), r#"{"version":"dev"}"#);
        let first = fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
            .unwrap();
        let cached = first.path.clone();
        let original = read_tree(&cached);
        drop(first);
        write(&fixture._temp.path().join("outside"), "outside");
        let target = match kind {
            "relative" => Path::new("..").join("outside"),
            "absolute" => fixture.source.join("lib").join("a").join("one.py"),
            "indirect" => {
                symlink(".", fixture.source.join("alias")).unwrap();
                Path::new("alias").join("..").join("outside")
            }
            "unresolved" => {
                symlink(".", fixture.source.join("alias")).unwrap();
                Path::new("alias")
                    .join("missing")
                    .join("..")
                    .join("..")
                    .join("outside")
            }
            _ => unreachable!(),
        };
        symlink(target, fixture.source.join("link")).unwrap();

        let error = fixture
            .store
            .ensure_development(&key, &fixture.source, &Quiet, &|_| Ok(()))
            .expect_err("unsafe links must not be cached");
        assert!(error.to_string().contains("must stay within its source"));
        assert_eq!(read_tree(&cached), original);
    }
}

#[test]
fn versions_of_one_bundle_are_cached_separately() {
    let fixture = fixture();
    let first = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap();
    let second = fixture
        .store
        .ensure(&key("2.0.0"), &fixture.source, &Quiet)
        .unwrap();

    assert_ne!(first.path, second.path);
    assert_eq!(fixture.store.list().len(), 2);
}

#[test]
fn v1_upgrade_requires_confirmation_and_preserves_cached_entries() {
    let fixture = fixture();
    let original = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap()
        .path;
    let legacy = original.with_file_name("1.0.0");
    fs::rename(&original, &legacy).unwrap();
    let state_path = legacy.join(".store").join("state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["format"] = serde_json::json!(1);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UpgradeRequired { .. })
    ));
    assert!(Store::upgrade(fixture.store.root(), false).is_err());
    assert!(legacy.exists());
    assert_eq!(Store::upgrade(fixture.store.root(), true).unwrap(), 1);
    assert!(!legacy.exists());
    let upgraded = Store::open(fixture.store.root()).unwrap();
    assert!(upgraded.lookup(&key("1.0.0")).is_some());
    assert_eq!(read_tree(&original), read_tree(&fixture.source));
}

#[test]
fn v1_upgrade_refuses_newer_entry_formats_without_modifying_them() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let canonical = entry.path.clone();
    drop(entry);
    let legacy = canonical.with_file_name("1.0");
    fs::rename(&canonical, &legacy).unwrap();
    let state_path = legacy.join(".store").join("state.json");
    let state = r#"{"format":999,"newer_layout":true}"#;
    fs::write(&state_path, state).unwrap();
    let key_path = legacy.join(".store").join("key.json");
    let key_before = fs::read(&key_path).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    assert!(matches!(
        Store::upgrade(fixture.store.root(), true),
        Err(StoreError::UnsupportedFormat { found: 999, .. })
    ));
    assert!(legacy.exists());
    assert!(!canonical.exists());
    assert_eq!(fs::read_to_string(state_path).unwrap(), state);
    assert_eq!(fs::read(key_path).unwrap(), key_before);
}

#[test]
fn v1_upgrade_refuses_a_conflicting_recorded_key() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let legacy = entry.path.with_file_name("1.0");
    drop(entry);
    fs::rename(fixture.store.entry_path(&key), &legacy).unwrap();
    crate::state::write_key(&legacy, &EntryKey::new("other", "tool", "1.0").unwrap()).unwrap();
    let original = fs::read(legacy.join(".store").join("key.json")).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    assert!(matches!(
        Store::upgrade(fixture.store.root(), true),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert_eq!(
        fs::read(legacy.join(".store").join("key.json")).unwrap(),
        original
    );
    assert_eq!(read_tree(&legacy), read_tree(&fixture.source));
}

#[cfg(unix)]
#[test]
fn v1_upgrade_refuses_symlinked_bookkeeping() {
    use std::os::unix::fs::symlink;

    for kind in ["directory", "key", "state"] {
        let fixture = fixture();
        let key = key("1.0");
        let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
        let path = entry.path.clone();
        drop(entry);
        let metadata = path.join(".store");
        let outside = fixture._temp.path().join("outside");
        if kind == "directory" {
            fs::rename(&metadata, &outside).unwrap();
            symlink(&outside, &metadata).unwrap();
        } else {
            fs::write(&outside, "preserve").unwrap();
            let file = metadata.join(if kind == "key" {
                "key.json"
            } else {
                "state.json"
            });
            fs::remove_file(&file).unwrap();
            symlink(&outside, file).unwrap();
        }
        let before = if kind == "directory" {
            fs::read(outside.join("key.json")).unwrap()
        } else {
            fs::read(&outside).unwrap()
        };
        fs::write(
            fixture.store.root().join("store.json"),
            r#"{"format":1,"created_by":"old"}"#,
        )
        .unwrap();

        assert!(Store::upgrade(fixture.store.root(), true).is_err());
        let after = if kind == "directory" {
            fs::read(outside.join("key.json")).unwrap()
        } else {
            fs::read(&outside).unwrap()
        };
        assert_eq!(after, before);
    }
}

#[cfg(unix)]
#[test]
fn v1_upgrade_preserves_dangling_symlinks_at_normalized_destinations() {
    use std::os::unix::fs::symlink;

    for refusal_record in [false, true] {
        let fixture = fixture();
        let key = key("1.0");
        let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
        let canonical = entry.path.clone();
        drop(entry);
        let legacy = canonical.with_file_name("1.0");
        fs::rename(&canonical, &legacy).unwrap();
        let target = if refusal_record {
            let refused = fixture.store.root().join("refused");
            let old = refused.join("ext~python~1.0.json");
            refusal::write(&old, &Refusal::path_too_long(123)).unwrap();
            refused.join("ext~python~v1.0.json")
        } else {
            canonical
        };
        symlink("missing-target", &target).unwrap();
        fs::write(
            fixture.store.root().join("store.json"),
            r#"{"format":1,"created_by":"old"}"#,
        )
        .unwrap();

        let error = Store::upgrade(fixture.store.root(), true)
            .expect_err("a dangling destination must stop the upgrade");
        assert!(
            error.to_string().contains("unrecognized cache entry")
                || matches!(error, StoreError::CachePathConflict { .. }),
            "{error}"
        );
        assert!(fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(legacy.exists());
    }
}

#[test]
fn upgraded_max_length_numeric_version_remains_listable_and_removable() {
    let fixture = fixture();
    let version = "1".repeat(64);
    let key = EntryKey::new("ext", "python", &version).unwrap();
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let canonical = entry.path.clone();
    drop(entry);
    let legacy = canonical.with_file_name(&version);
    fs::rename(&canonical, &legacy).unwrap();
    fs::remove_file(legacy.join(".store").join("key.json")).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    assert_eq!(Store::upgrade(fixture.store.root(), true).unwrap(), 1);
    let upgraded = Store::open(fixture.store.root()).unwrap();
    assert!(upgraded.lookup(&key).is_some());
    assert_eq!(upgraded.list().len(), 1);
    assert_eq!(upgraded.clear().removed, vec![key]);
    assert!(!canonical.exists());
}

#[test]
fn v1_upgrade_can_resume_after_some_versions_were_renamed() {
    let fixture = fixture();
    for version in ["1.0", "2.0"] {
        let entry = fixture
            .store
            .ensure(&key(version), &fixture.source, &Quiet)
            .unwrap();
        drop(entry);
    }
    let pending = fixture.store.entry_path(&key("2.0"));
    let legacy = pending.with_file_name("2.0");
    fs::rename(&pending, &legacy).unwrap();
    for path in [fixture.store.entry_path(&key("1.0")), legacy.clone()] {
        fs::remove_file(path.join(".store").join("key.json")).unwrap();
    }
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    assert_eq!(Store::upgrade(fixture.store.root(), true).unwrap(), 1);
    let upgraded = Store::open(fixture.store.root()).unwrap();
    for version in ["1.0", "2.0"] {
        assert!(upgraded.lookup(&key(version)).is_some());
        assert_eq!(
            read_tree(&upgraded.entry_path(&key(version))),
            read_tree(&fixture.source)
        );
    }
    assert_eq!(Store::upgrade(fixture.store.root(), true).unwrap(), 0);
}

#[test]
fn v1_upgrade_rejects_conflicting_version_aliases_without_modifying_them() {
    let fixture = fixture();
    let canonical = fixture
        .store
        .ensure(&key("v1.0.0"), &fixture.source, &Quiet)
        .unwrap()
        .path;
    let legacy = canonical.with_file_name("1.0.0");
    write(&legacy.join("original.txt"), "keep");
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();
    assert!(matches!(
        Store::upgrade(fixture.store.root(), true),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert!(legacy.join("original.txt").is_file());
    assert_eq!(read_tree(&canonical), read_tree(&fixture.source));
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UpgradeRequired { .. })
    ));
}

#[test]
fn v1_upgrade_refuses_unrecognized_entry_paths_without_modifying_them() {
    let fixture = fixture();
    let unknown = fixture
        .store
        .root()
        .join("bundles")
        .join("gt")
        .join("tool")
        .join("bad version");
    write(&unknown.join("keep.txt"), "keep");
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    let error = Store::upgrade(fixture.store.root(), true).unwrap_err();
    assert!(error.to_string().contains("cannot safely upgrade"));
    assert_eq!(
        fs::read_to_string(unknown.join("keep.txt")).unwrap(),
        "keep"
    );
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UpgradeRequired { .. })
    ));
}

#[test]
fn v1_upgrade_refuses_unidentified_version_directories() {
    let fixture = fixture();
    let legacy = fixture
        .store
        .root()
        .join("bundles")
        .join("gt")
        .join("tool")
        .join("1.0");
    write(&legacy.join("payload.txt"), "preserve");
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();
    assert!(Store::upgrade(fixture.store.root(), true).is_err());
    assert_eq!(
        fs::read_to_string(legacy.join("payload.txt")).unwrap(),
        "preserve"
    );
    assert!(!legacy.with_file_name("v1.0").exists());
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UpgradeRequired { .. })
    ));
}

#[cfg(unix)]
#[test]
fn v1_upgrade_refuses_symlinked_version_directories() {
    use std::os::unix::fs::symlink;

    let fixture = fixture();
    let parent = fixture.store.root().join("bundles").join("gt").join("tool");
    fs::create_dir_all(&parent).unwrap();
    symlink(&fixture.source, parent.join("1.0")).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();
    assert!(Store::upgrade(fixture.store.root(), true).is_err());
    assert!(fs::symlink_metadata(parent.join("1.0"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!parent.join("v1.0").exists());
}

#[test]
fn v1_upgrade_refuses_a_metadata_named_version_without_modifying_it() {
    let fixture = fixture();
    let legacy = fixture
        .store
        .root()
        .join("bundles")
        .join("gt")
        .join("tool")
        .join(".store");
    write(&legacy.join("payload.txt"), "preserve");
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    let error = Store::upgrade(fixture.store.root(), true).unwrap_err();
    assert!(error.to_string().contains("reserved for store metadata"));
    assert_eq!(
        fs::read_to_string(legacy.join("payload.txt")).unwrap(),
        "preserve"
    );
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UpgradeRequired { .. })
    ));
}

#[test]
fn v1_upgrade_normalizes_existing_refusal_records() {
    let fixture = fixture();
    let refused = fixture.store.root().join("refused");
    let old = refused.join("ext~python~1.0.json");
    let canonical = refused.join("ext~python~v1.0.json");
    refusal::write(&old, &Refusal::path_too_long(123)).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    Store::upgrade(fixture.store.root(), true).unwrap();
    assert!(!old.exists());
    assert_eq!(refusal::read(&canonical).unwrap().longest, 123);
}

#[test]
fn missing_store_marker_does_not_ignore_existing_refusal_records() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("store");
    let record = root.join("refused").join("ext~python~1.0.json");
    refusal::write(&record, &Refusal::path_too_long(123)).unwrap();

    assert!(matches!(
        Store::open_existing(&root),
        Err(StoreError::DamagedStoreMarker { .. })
    ));
    assert!(matches!(
        Store::open(&root),
        Err(StoreError::DamagedStoreMarker { .. })
    ));
    assert!(!root.join("store.json").exists());
    assert_eq!(refusal::read(&record).unwrap().longest, 123);
}

#[test]
fn v1_upgrade_refuses_conflicting_refusal_aliases_before_moving_entries() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let canonical = entry.path.clone();
    drop(entry);
    let legacy = canonical.with_file_name("1.0");
    fs::rename(&canonical, &legacy).unwrap();
    let refused = fixture.store.root().join("refused");
    let old = refused.join("ext~python~1.0.json");
    let new = refused.join("ext~python~v1.0.json");
    refusal::write(&old, &Refusal::path_too_long(123)).unwrap();
    refusal::write(&new, &Refusal::path_too_long(456)).unwrap();
    fs::write(
        fixture.store.root().join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();

    assert!(matches!(
        Store::upgrade(fixture.store.root(), true),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert!(legacy.exists());
    assert!(!canonical.exists());
    assert_eq!(refusal::read(&old).unwrap().longest, 123);
    assert_eq!(refusal::read(&new).unwrap().longest, 456);
}

#[test]
fn a_directory_without_a_record_is_preserved_until_explicitly_cleared() {
    let fixture = fixture();
    let key = key("1.0.0");
    let entry = fixture.store.entry_path(&key);
    write(&entry.join("leftover.txt"), "from a crash");
    assert!(fixture.store.lookup(&key).is_none());

    assert!(matches!(
        fixture.store.ensure(&key, &fixture.source, &Quiet),
        Err(StoreError::CachePathConflict { .. })
    ));
    assert!(entry.join("leftover.txt").exists());
    assert_eq!(fixture.store.clear().removed, vec![key.clone()]);
    let ensured = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
    assert!(!entry.join("leftover.txt").exists());
    assert!(entry.join("lib/a/one.py").is_file());
}

#[test]
fn a_failed_fill_leaves_no_entry_and_no_staging() {
    let fixture = fixture();
    let key = key("1.0.0");
    let missing = fixture.source.join("does-not-exist");

    let error = fixture
        .store
        .ensure(&key, &missing, &Quiet)
        .expect_err("a missing source cannot be cached");

    assert!(matches!(error, StoreError::InvalidSource { .. }));
    assert!(fixture.store.lookup(&key).is_none());
    assert!(!fixture.store.entry_path(&key).exists());
}

#[test]
fn a_copy_that_fails_partway_publishes_nothing() {
    let fixture = fixture();
    let key = key("1.0.0");
    let locked = fixture.source.join("lib/a/one.py");

    // Make one file unreadable after the plan could still see it.
    #[cfg(windows)]
    let _hold = {
        use std::os::windows::fs::OpenOptionsExt;
        File::options()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .expect("file is locked")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
        if File::open(&locked).is_ok() {
            // Running as root: permissions cannot make a file unreadable.
            return;
        }
    }

    let result = fixture.store.ensure(&key, &fixture.source, &Quiet);

    assert!(result.is_err(), "the unreadable file must fail the fill");
    assert!(fixture.store.lookup(&key).is_none());
    assert!(!fixture.store.entry_path(&key).exists());
    let staging = fixture.store.root().join(".staging");
    let leftovers = fs::read_dir(&staging).map(|entries| entries.count());
    assert_eq!(leftovers.unwrap_or(0), 0, "staging must be cleaned up");
}

#[test]
fn concurrent_ensures_fill_an_entry_exactly_once() {
    let fixture = fixture();
    for index in 0..300 {
        write(
            &fixture.source.join(format!("many/file_{index:03}.txt")),
            "x",
        );
    }
    let key = key("1.0.0");
    let observer = Counting::default();
    let barrier = Barrier::new(6);

    let paths: Vec<PathBuf> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                scope.spawn(|| {
                    // Each thread opens its own handle, as separate processes would.
                    let store = Store::open(fixture.store.root()).expect("store opens");
                    barrier.wait();
                    store
                        .ensure(&key, &fixture.source, &observer)
                        .expect("ensure succeeds")
                        .path
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("thread finishes"))
            .collect()
    });

    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert!(paths.iter().all(|path| path == &paths[0]));
    assert_eq!(
        fixture.store.lookup(&key).expect("cached").files,
        304,
        "the entry must be complete, not a partial copy"
    );
}

#[test]
fn cache_hit_can_read_while_another_reader_holds_the_tree_lock() {
    let fixture = fixture();
    let key = key("1.0");
    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());
    let lock = crate::lock::LockFile::open(&fixture.store.root().join("locks").join(".tree.lock"))
        .unwrap();
    assert!(lock.try_shared().unwrap());
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let store = fixture.store.clone();
        let source = &fixture.source;
        let key = &key;
        scope.spawn(move || sender.send(store.ensure(key, source, &Quiet)).unwrap());
        let result = receiver.recv_timeout(Duration::from_secs(5));
        lock.unlock().unwrap();
        assert_eq!(result.unwrap().unwrap().outcome, Outcome::Hit);
    });
}

/// Runs `work` on a thread of its own and gives it `limit` to finish, so a lock
/// that is never granted fails the test instead of hanging it.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    result
        .recv_timeout(limit)
        .expect("it did not finish: something waits for a lock that is never granted")
}

/// Does something when the first envoy starts waiting.
struct WhenWaiting {
    act: Box<dyn Fn() + Send + Sync>,
    done: AtomicBool,
}

impl Observer for WhenWaiting {
    fn waiting(&self, _key: &EntryKey) {
        if !self.done.swap(true, Ordering::SeqCst) {
            (self.act)();
        }
    }
}

/// Make `key` usable the way a finished fill does, without going through the
/// store.
fn publish_by_hand(store: &Store, key: &EntryKey) {
    let entry = store.entry_path(key);
    write(&entry.join("lib/one.py"), "one");
    crate::state::write_state(
        &entry,
        &EntryState {
            format: STORE_FORMAT,
            complete: true,
            bytes: 3,
            files: 1,
            source: String::new(),
            filled_at: 0,
            created_by: String::new(),
            longest: None,
        },
    )
    .expect("state is written");
    crate::state::write_key(&entry, key).expect("key is written");
}

#[test]
fn an_envoy_waiting_to_fill_does_not_wait_for_a_lease_on_what_another_filled() {
    let fixture = fixture();
    let key = key("1.0.0");

    // Another envoy found the entry missing, as this one did, and holds its lock.
    let other = fixture.store.lock_for(&key).expect("lock opens");
    assert!(other.try_shared().expect("lock is asked for"));

    // It fills the entry while this envoy waits, then runs from it for as long
    // as it likes, never giving up its hold on the lock.
    let (store, published) = (fixture.store.clone(), key.clone());
    let observer = Arc::new(WhenWaiting {
        act: Box::new(move || publish_by_hand(&store, &published)),
        done: AtomicBool::new(false),
    });

    let (store, source, wanted) = (fixture.store.clone(), fixture.source.clone(), key.clone());
    let outcome = within(Duration::from_secs(10), move || {
        store
            .ensure(&wanted, &source, observer.as_ref())
            .map(|ensured| ensured.outcome)
    });

    assert!(
        matches!(outcome, Ok(Outcome::Hit)),
        "the entry is there, so it is used as it is: {outcome:?}"
    );
    drop(other);
}

#[test]
fn threads_asking_for_one_entry_fill_it_once_and_none_waits_on_another() {
    let fixture = fixture();
    for index in 0..300 {
        write(
            &fixture.source.join(format!("many/file_{index:03}.txt")),
            "x",
        );
    }
    let observer = Arc::new(Counting::default());

    let (store, source, counts) = (
        fixture.store.clone(),
        fixture.source.clone(),
        Arc::clone(&observer),
    );
    let held = within(Duration::from_secs(30), move || {
        let (key, barrier) = (key("1.0.0"), Barrier::new(6));
        // One store, shared as the threads of one envoy share it. Each result
        // is kept, so every thread keeps its lease as a running command does.
        thread::scope(|scope| {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        store
                            .ensure(&key, &source, counts.as_ref())
                            .expect("ensure succeeds")
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("thread finishes"))
                .collect::<Vec<_>>()
        })
    });

    assert_eq!(observer.started.load(Ordering::SeqCst), 1);
    assert_eq!(
        observer.waited.load(Ordering::SeqCst),
        0,
        "threads of one envoy take turns, so none is told to wait for another envoy"
    );
    let filled = held
        .iter()
        .filter(|ensured| matches!(ensured.outcome, Outcome::Filled { .. }))
        .count();
    assert_eq!(filled, 1, "one filled it and the rest used it");
}

#[test]
fn reusing_an_entry_refreshes_a_stale_last_used_stamp() {
    let fixture = fixture();
    let key = key("1.0.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    set_last_used(&entry.path, 2 * DAY);
    let before = fixture.store.list()[0].last_used;

    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());

    assert!(fixture.store.list()[0].last_used > before + DAY);
}

#[test]
fn prune_removes_only_entries_idle_longer_than_the_limit() {
    let fixture = fixture();
    let old = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap();
    let fresh = fixture
        .store
        .ensure(&key("2.0.0"), &fixture.source, &Quiet)
        .unwrap();
    set_last_used(&old.path, 31 * DAY);
    set_last_used(&fresh.path, 29 * DAY);
    let old_path = old.path.clone();
    drop((old, fresh));

    let report = fixture.store.prune(&PrunePolicy::idle_for(30 * DAY));

    assert_eq!(report.removed, vec![key("1.0.0")]);
    assert_eq!(report.freed_bytes, 14);
    assert!(!old_path.exists());
    assert!(fixture.store.lookup(&key("2.0.0")).is_some());
    let trash = fs::read_dir(fixture.store.root().join(".trash"))
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(trash, 0, "removed entries are deleted, not left in trash");
}

#[test]
fn prune_leaves_an_entry_that_is_in_use() {
    let fixture = fixture();
    let key = key("1.0.0");
    let in_use = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    set_last_used(&in_use.path, 40 * DAY);

    let blocked = fixture.store.prune(&PrunePolicy::idle_for(30 * DAY));
    assert!(blocked.removed.is_empty());
    assert_eq!(blocked.in_use, vec![key.clone()]);
    assert!(fixture.store.lookup(&key).is_some());

    drop(in_use);
    let released = fixture.store.prune(&PrunePolicy::idle_for(30 * DAY));
    assert_eq!(released.removed, vec![key.clone()]);
    assert!(fixture.store.lookup(&key).is_none());
}

#[test]
fn clear_reports_damaged_identity_separately_from_live_leases() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let path = entry.path.clone();
    drop(entry);
    fs::write(path.join(".store").join("key.json"), "invalid").unwrap();

    let report = fixture.store.clear();
    assert!(report.in_use.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, key);
    assert!(path.exists());
}

#[test]
fn clear_preserves_a_mismatched_key_even_when_state_is_damaged() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let path = entry.path.clone();
    drop(entry);
    fs::write(path.join(".store").join("state.json"), "invalid").unwrap();
    crate::state::write_key(&path, &EntryKey::new("other", "tool", "1.0").unwrap()).unwrap();

    let report = fixture.store.clear();
    assert!(report.removed.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(read_tree(&path), read_tree(&fixture.source));
}

#[test]
fn removal_rechecks_the_entry_format_after_listing() {
    let fixture = fixture();
    let key = key("1.0");
    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());
    let info = fixture.store.list().remove(0);
    let state_path = info.path.join(".store").join("state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state["format"] = serde_json::json!(STORE_FORMAT + 1);
    fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();

    assert!(matches!(
        fixture
            .store
            .remove_entry_with(&info, |_| panic!("newer entry must not be deleted")),
        Err(StoreError::UnsupportedFormat { .. })
    ));
    assert!(info.path.exists());
}

#[test]
fn deleting_a_retired_entry_does_not_hold_the_tree_lock() {
    let fixture = fixture();
    let key = key("1.0");
    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());
    let info = fixture.store.list().remove(0);
    let mut tree_was_available = false;
    assert!(fixture
        .store
        .remove_entry_with(&info, |path| {
            let lock =
                crate::lock::LockFile::open(&fixture.store.root().join("locks").join(".tree.lock"))
                    .unwrap();
            tree_was_available = lock.try_exclusive().unwrap();
            crate::fill::remove_tree(path);
        })
        .unwrap());
    assert!(
        tree_was_available,
        "recursive deletion must not hold the tree lock"
    );
}

#[test]
fn replacing_an_entry_does_not_hold_the_tree_lock_during_deletion() {
    let fixture = fixture();
    let key = key("1.0");
    drop(fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap());
    let staging = fixture._temp.path().join("replacement");
    write(&staging.join("new.txt"), "new");
    let mut tree_was_available = false;
    let mut retired = None;
    fixture
        .store
        .publish_with(&key, &staging, |path| {
            let lock =
                crate::lock::LockFile::open(&fixture.store.root().join("locks").join(".tree.lock"))
                    .unwrap();
            tree_was_available = lock.try_exclusive().unwrap();
            retired = Some(path.to_path_buf());
        })
        .unwrap();
    assert!(
        tree_was_available,
        "recursive deletion must not hold the tree lock"
    );
    assert_eq!(
        fs::read_to_string(fixture.store.entry_path(&key).join("new.txt")).unwrap(),
        "new"
    );
    let retired = retired.unwrap();
    assert!(retired.starts_with(fixture.store.root().join(".trash")));
    assert!(retired.exists());
    fixture.store.clean_orphans_older_than(Duration::ZERO);
    assert!(!retired.exists());
}

#[test]
fn failed_replacement_restores_the_previous_entry() {
    let fixture = fixture();
    let key = key("1.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    let path = entry.path.clone();
    let original = read_tree(&path);
    drop(entry);
    let missing = fixture._temp.path().join("missing-staging");

    assert!(fixture
        .store
        .publish_with(&key, &missing, |_| panic!(
            "previous entry must not be deleted"
        ))
        .is_err());
    assert!(fixture.store.lookup(&key).is_some());
    assert_eq!(read_tree(&path), original);
}

#[test]
fn failed_restoration_preserves_recovery_data_during_orphan_cleanup() {
    let fixture = fixture();
    let retired = fixture.store.root().join(".recovery").join("previous");
    let occupied = fixture.store.root().join("occupied");
    write(&retired.join("payload.txt"), "preserve");
    write(&occupied.join("other.txt"), "other");

    assert!(crate::store::restore_retired(&retired, &occupied).is_err());
    fixture.store.clean_orphans_older_than(Duration::ZERO);
    assert_eq!(
        fs::read_to_string(retired.join("payload.txt")).unwrap(),
        "preserve"
    );
    assert_eq!(
        fs::read_to_string(occupied.join("other.txt")).unwrap(),
        "other"
    );
}

#[test]
fn prune_honours_a_keep_marker_unless_told_to_ignore_it() {
    let fixture = fixture();
    let key = key("1.0.0");
    let entry = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();
    set_last_used(&entry.path, 40 * DAY);
    write(&entry.path.join(".store/keep"), "");
    drop(entry);

    assert!(fixture
        .store
        .prune(&PrunePolicy::idle_for(30 * DAY))
        .removed
        .is_empty());

    let policy = PrunePolicy {
        ignore_keep: true,
        ..PrunePolicy::idle_for(30 * DAY)
    };
    assert_eq!(fixture.store.prune(&policy).removed, vec![key]);
}

#[test]
fn prune_with_a_size_limit_evicts_the_least_recently_used_first() {
    let fixture = fixture();
    for (version, age) in [("1.0.0", 3), ("2.0.0", 2), ("3.0.0", 1)] {
        let entry = fixture
            .store
            .ensure(&key(version), &fixture.source, &Quiet)
            .unwrap();
        set_last_used(&entry.path, age * DAY);
    }

    // Three entries of 14 bytes; a 20 byte limit leaves room for one.
    let policy = PrunePolicy {
        max_bytes: Some(20),
        ..PrunePolicy::idle_for(30 * DAY)
    };
    let report = fixture.store.prune(&policy);

    assert_eq!(report.removed, vec![key("1.0.0"), key("2.0.0")]);
    assert!(fixture.store.lookup(&key("3.0.0")).is_some());
}

#[test]
fn a_dry_run_reports_without_removing() {
    let fixture = fixture();
    let entry = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap();
    set_last_used(&entry.path, 40 * DAY);
    drop(entry);

    let policy = PrunePolicy {
        dry_run: true,
        ..PrunePolicy::idle_for(30 * DAY)
    };
    let report = fixture.store.prune(&policy);

    assert_eq!(report.removed, vec![key("1.0.0")]);
    assert!(fixture.store.lookup(&key("1.0.0")).is_some());
}

#[test]
fn clear_removes_every_entry_that_is_not_in_use() {
    let fixture = fixture();
    drop(
        fixture
            .store
            .ensure(&key("1.0.0"), &fixture.source, &Quiet)
            .unwrap(),
    );
    let held = fixture
        .store
        .ensure(&key("2.0.0"), &fixture.source, &Quiet)
        .unwrap();

    let report = fixture.store.clear();

    assert_eq!(report.removed, vec![key("1.0.0")]);
    assert_eq!(report.in_use, vec![key("2.0.0")]);
    drop(held);
}

#[test]
fn orphaned_staging_and_trash_are_cleaned_up() {
    let fixture = fixture();
    let staging = fixture.store.root().join(".staging/dead-fill");
    let trash = fixture.store.root().join(".trash/dead-removal");
    write(&staging.join("half-copied.bin"), "partial");
    write(&trash.join("old.bin"), "old");

    fixture.store.clean_orphans_older_than(Duration::ZERO);

    assert!(!staging.exists());
    assert!(!trash.exists());
}

#[test]
fn a_store_or_entry_from_a_newer_envoy_is_left_alone() {
    let fixture = fixture();
    let newer = fixture.store.root().join("store.json");
    fs::write(&newer, r#"{"format": 99, "created_by": "9.9.9"}"#).expect("marker is written");
    assert!(matches!(
        Store::open(fixture.store.root()),
        Err(StoreError::UnsupportedFormat { found: 99, .. })
    ));
    fs::write(&newer, r#"{"format": 1, "created_by": "0.0.0"}"#).expect("marker is restored");

    let key = key("1.0.0");
    let entry = fixture.store.entry_path(&key);
    write(
        &entry.join(".store/state.json"),
        r#"{"format": 99, "complete": true, "bytes": 1, "files": 1, "source": "x", "filled_at": 0, "created_by": "9.9.9"}"#,
    );

    assert!(matches!(
        fixture.store.ensure(&key, &fixture.source, &Quiet),
        Err(StoreError::UnsupportedFormat { found: 99, .. })
    ));
    let mut policy = PrunePolicy::everything();
    policy.max_idle = Duration::ZERO;
    assert!(fixture.store.prune(&policy).removed.is_empty());
    assert!(entry.exists());
}

/// A store whose root is too deep for the source's deepest file to fit under it,
/// while long paths are off. Nothing from the machine's environment may change
/// the limit, so no cap is set either.
fn too_deep_for_the_store(temp: &Path) -> (Store, PathBuf) {
    let root = (0..9).fold(temp.join("store"), |path, level| {
        path.join(format!("deep_root_{level}"))
    });
    let store = Store::open(&root)
        .expect("store opens")
        .with_long_paths(LongPaths::Off)
        .with_path_cap(PathCap::Unset);
    let source = temp.join("source");
    let deep = (0..12).fold(source.clone(), |path, level| {
        path.join(format!("nested_{level:05}"))
    });
    write(&deep.join("leaf.txt"), "deep");
    (store, source)
}

#[test]
fn an_entry_whose_paths_would_be_too_long_is_refused() {
    let temp = tempdir().expect("tempdir is created");
    let (store, source) = too_deep_for_the_store(temp.path());

    let error = store
        .ensure(&key("1.0.0"), &source, &Quiet)
        .expect_err("paths over the limit are refused");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                remembered: false,
                ..
            }
        ),
        "{error}"
    );
    assert!(store.lookup(&key("1.0.0")).is_none());
}

#[test]
fn a_refused_entry_is_not_walked_again() {
    let temp = tempdir().expect("tempdir is created");
    let (store, source) = too_deep_for_the_store(temp.path());
    let key = key("1.0.0");
    store
        .ensure(&key, &source, &Quiet)
        .expect_err("the first run finds the entry does not fit");

    // With the source gone, only a remembered answer can explain a refusal.
    fs::remove_dir_all(&source).expect("source is removed");
    let error = store
        .ensure(&key, &source, &Quiet)
        .expect_err("the refusal is remembered");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                remembered: true,
                ..
            }
        ),
        "{error}"
    );
}

/// A source whose one file has a path of exactly `longest` characters.
fn source_with_longest_path(parent: &Path, longest: usize) -> PathBuf {
    let source = parent.join("source");
    write(&source.join("d".repeat(longest - 2)).join("f"), "x");
    source
}

#[test]
fn the_path_limit_is_measured_at_the_final_location() {
    let temp = tempdir().expect("tempdir is created");
    let store = Store::open(temp.path().join("store"))
        .expect("store opens")
        .with_long_paths(LongPaths::Off)
        .with_path_cap(PathCap::Unset);
    let fits = EntryKey::new("a", "b", "1").expect("key is valid");
    let over = EntryKey::new("a", "b", "2").expect("key is valid");
    let longest = 250 - (store.entry_path(&fits).as_os_str().len() + 1);
    assert!(
        longest > 2 && longest < 255,
        "the temp dir is unusable here"
    );

    // Only the final location counts. A staging path is longer than it by a few
    // characters here, and still works because std gives it the long-path prefix.
    let at_limit = source_with_longest_path(&temp.path().join("fits"), longest);
    store
        .ensure(&fits, &at_limit, &Quiet)
        .expect("a path exactly at the limit is cached");

    let too_long = source_with_longest_path(&temp.path().join("over"), longest + 1);
    let error = store
        .ensure(&over, &too_long, &Quiet)
        .expect_err("a path one character over is refused");
    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                needed: 251,
                limit: 250,
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn the_limit_follows_the_long_paths_setting() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let key = key("1.0.0");
    let error = off
        .ensure(&key, &source, &Quiet)
        .expect_err("a deep bundle does not fit while long paths are off");
    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                remembered: false,
                ..
            }
        ),
        "{error}"
    );
    let record = off.refusal_path(&key);
    assert!(record.exists(), "the refusal is remembered");

    // The same store once long paths are on: the remembered refusal no longer holds.
    let on = off.clone().with_long_paths(LongPaths::On);
    assert!(on.refusal(&key).is_none());
    let ensured = on
        .ensure(&key, &source, &Quiet)
        .expect("a deep bundle is cached once long paths are on");

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
    assert!(!record.exists(), "the refusal is forgotten");
    assert!(on.lookup(&key).is_some());
}

#[test]
fn a_system_without_the_limit_never_refuses() {
    let temp = tempdir().expect("tempdir is created");
    let (store, source) = too_deep_for_the_store(temp.path());
    let store = store.with_long_paths(LongPaths::NotWindows);

    let ensured = store
        .ensure(&key("1.0.0"), &source, &Quiet)
        .expect("no limit applies");

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
}

#[test]
fn a_store_keeps_to_the_machines_setting_unless_told_otherwise() {
    let temp = tempdir().expect("tempdir is created");
    let store = Store::open(temp.path().join("store")).expect("store opens");
    assert_eq!(store.long_paths(), LongPaths::detect());

    assert_eq!(
        store.with_long_paths(LongPaths::Off).long_paths(),
        LongPaths::Off
    );
}

#[test]
fn a_store_reads_the_cap_from_the_environment_unless_told_otherwise() {
    let temp = tempdir().expect("tempdir is created");
    let store = Store::open(temp.path().join("store")).expect("store opens");
    assert_eq!(store.path_cap(), &PathCap::from_environment());

    assert_eq!(
        store.with_path_cap(PathCap::Limit(120)).path_cap(),
        &PathCap::Limit(120)
    );
}

#[test]
fn a_cap_lowers_the_limit_below_what_long_paths_allow() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.with_long_paths(LongPaths::On);
    let key = key("1.0.0");

    let error = on
        .clone()
        .with_path_cap(PathCap::Limit(250))
        .ensure(&key, &source, &Quiet)
        .expect_err("a deep bundle does not fit under the cap");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                capped: true,
                remembered: false,
                ..
            }
        ),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .ends_with("the limit is 250 (set by ENVOY_CACHE_MAX_PATH)"),
        "{error}"
    );
    assert!(on.lookup(&key).is_none());

    let roomy = on
        .with_path_cap(PathCap::Limit(5_000))
        .ensure(&key, &source, &Quiet)
        .expect("a cap above the bundle's depth refuses nothing");
    assert!(matches!(roomy.outcome, Outcome::Filled { .. }));
}

#[test]
fn raising_or_removing_the_cap_lets_a_refused_bundle_in() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let capped = off
        .with_long_paths(LongPaths::On)
        .with_path_cap(PathCap::Limit(250));
    let key = key("1.0.0");
    capped
        .ensure(&key, &source, &Quiet)
        .expect_err("it does not fit under the cap");
    let record = capped.refusal_path(&key);
    assert!(record.exists(), "the refusal is remembered");

    // A cap that still refuses it keeps the record.
    let still = capped.clone().with_path_cap(PathCap::Limit(260));
    assert!(still.refusal(&key).is_some());

    let removed = capped.with_path_cap(PathCap::Unset);
    assert!(removed.refusal(&key).is_none());
    let ensured = removed
        .ensure(&key, &source, &Quiet)
        .expect("it is cached once the cap is gone");

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
    assert!(!record.exists(), "the refusal is forgotten");
}

#[test]
fn an_entry_cached_before_the_cap_is_set_aside_by_it() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let uncapped = off.with_long_paths(LongPaths::On);
    let capped = uncapped.clone().with_path_cap(PathCap::Limit(250));
    let key = key("1.0.0");
    uncapped
        .ensure(&key, &source, &Quiet)
        .expect("it is cached while no cap applies");
    assert!(
        capped.refusal(&key).is_some(),
        "diagnose can tell before any run has"
    );

    let error = capped
        .ensure(&key, &source, &Quiet)
        .expect_err("it no longer fits");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                capped: true,
                remembered: false,
                ..
            }
        ),
        "{error}"
    );
    let again = capped
        .ensure(&key, &source, &Quiet)
        .expect_err("it still does not fit");
    assert!(
        matches!(
            again,
            StoreError::PathTooLong {
                remembered: true,
                ..
            }
        ),
        "the second run says nothing new: {again}"
    );
    assert_eq!(capped.refusals().len(), 1, "cache status lists it");
    assert!(capped.lookup(&key).is_some(), "the files stay for prune");

    let ensured = uncapped
        .ensure(&key, &source, &Quiet)
        .expect("it fits again once the cap is removed");
    assert!(matches!(ensured.outcome, Outcome::Hit));
}

#[test]
fn a_cap_applies_where_the_machine_has_no_limit() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let store = off
        .with_long_paths(LongPaths::NotWindows)
        .with_path_cap(PathCap::Limit(250));

    let error = store
        .ensure(&key("1.0.0"), &source, &Quiet)
        .expect_err("the cap holds on every system");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                capped: true,
                ..
            }
        ),
        "{error}"
    );
}

#[test]
fn a_cap_cannot_raise_the_machines_limit() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let store = off.with_path_cap(PathCap::Limit(5_000));

    let error = store
        .ensure(&key("1.0.0"), &source, &Quiet)
        .expect_err("the machine's limit still applies");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                capped: false,
                ..
            }
        ),
        "{error}"
    );
    assert!(
        !error.to_string().contains("ENVOY_CACHE_MAX_PATH"),
        "{error}"
    );
}

#[test]
fn a_cap_that_cannot_be_used_changes_nothing() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let store = off
        .with_long_paths(LongPaths::On)
        .with_path_cap(PathCap::parse(Some("two hundred")));

    let ensured = store
        .ensure(&key("1.0.0"), &source, &Quiet)
        .expect("only the machine's limit applies");

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
}

#[test]
fn an_entry_cached_while_long_paths_were_on_is_set_aside_when_they_go_off() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.clone().with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet)
        .expect("it is cached while long paths are on");
    assert!(
        off.refusal(&key).is_some(),
        "diagnose can tell before any run has"
    );
    assert_eq!(off.refusals().len(), 1, "and so can cache status");
    assert!(
        !off.refusal_path(&key).exists(),
        "no run has recorded it yet"
    );

    let error = off
        .ensure(&key, &source, &Quiet)
        .expect_err("it no longer fits");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                limit: 250,
                remembered: false,
                ..
            }
        ),
        "{error}"
    );
    let again = off
        .ensure(&key, &source, &Quiet)
        .expect_err("it still does not fit");
    assert!(
        matches!(
            again,
            StoreError::PathTooLong {
                remembered: true,
                ..
            }
        ),
        "the second run says nothing new: {again}"
    );
    assert_eq!(
        off.refusals().len(),
        1,
        "cache status lists it once, recorded or not"
    );
    assert!(off.lookup(&key).is_some(), "the files stay for prune");

    let ensured = on
        .ensure(&key, &source, &Quiet)
        .expect("it fits again once long paths are back on");
    assert!(matches!(ensured.outcome, Outcome::Hit));
}

#[test]
fn an_entry_filled_before_depths_were_recorded_is_served_whatever_the_limit() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.clone().with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet).expect("it is cached");
    // An entry that an earlier envoy filled has no depth in its state.
    let state_file = on.entry_path(&key).join(".store/state.json");
    let mut state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("state reads"))
            .expect("state parses");
    state
        .as_object_mut()
        .expect("state is an object")
        .remove("longest")
        .expect("a depth was recorded");
    fs::write(&state_file, state.to_string()).expect("state is written");

    let ensured = off
        .ensure(&key, &source, &Quiet)
        .expect("it passed the fixed limit when it was filled");

    assert!(matches!(ensured.outcome, Outcome::Hit));
    assert!(off.refusal(&key).is_none());
}

#[test]
fn an_entry_found_to_fit_again_forgets_the_note_so_the_next_fall_is_said_again() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.clone().with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet)
        .expect("it is cached while long paths are on");
    let said = |store: &Store| {
        let error = store
            .ensure(&key, &source, &Quiet)
            .expect_err("it does not fit");
        matches!(
            error,
            StoreError::PathTooLong {
                remembered: false,
                ..
            }
        )
    };

    assert!(said(&off), "the first fall is said");
    assert!(!said(&off), "and not again");
    assert!(off.refusal_path(&key).exists());

    let hit = on.ensure(&key, &source, &Quiet).expect("it fits again");
    assert!(matches!(hit.outcome, Outcome::Hit));
    drop(hit);
    assert!(!off.refusal_path(&key).exists(), "the note is forgotten");

    assert!(said(&off), "the next fall is said again");
}

#[test]
fn envoys_that_find_an_entry_no_longer_fits_together_say_so_once() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.clone().with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet)
        .expect("it is cached while long paths are on");

    for round in 0..10 {
        let _ = fs::remove_file(off.refusal_path(&key));
        // Stores opened apart take no turns with each other, like separate envoys.
        let envoys: Vec<Store> = (0..8)
            .map(|_| {
                Store::open(off.root())
                    .expect("store opens")
                    .with_long_paths(LongPaths::Off)
                    .with_path_cap(PathCap::Unset)
            })
            .collect();
        let barrier = Barrier::new(envoys.len());

        let errors: Vec<StoreError> = thread::scope(|scope| {
            let running: Vec<_> = envoys
                .iter()
                .map(|envoy| {
                    let (barrier, key, source) = (&barrier, &key, &source);
                    scope.spawn(move || {
                        barrier.wait();
                        envoy
                            .ensure(key, source, &Quiet)
                            .expect_err("it no longer fits")
                    })
                })
                .collect();
            running
                .into_iter()
                .map(|run| run.join().expect("the envoy finishes"))
                .collect()
        });

        let said = errors
            .iter()
            .filter(|error| {
                matches!(
                    error,
                    StoreError::PathTooLong {
                        remembered: false,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            said, 1,
            "round {round}: one envoy says so and the rest stay quiet"
        );
    }
}

#[test]
fn an_entry_with_an_impossible_recorded_depth_is_set_aside_without_a_panic() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet).expect("it is cached");
    // A damaged state file can hold any number.
    let state_file = on.entry_path(&key).join(".store/state.json");
    let mut state: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&state_file).expect("state reads"))
            .expect("state parses");
    state["longest"] = serde_json::json!(u64::MAX);
    fs::write(&state_file, state.to_string()).expect("state is written");

    let error = on
        .ensure(&key, &source, &Quiet)
        .expect_err("no path is that long");

    assert!(
        matches!(
            error,
            StoreError::PathTooLong {
                needed: usize::MAX,
                ..
            }
        ),
        "{error}"
    );
    assert!(on.refusal(&key).is_some());
}

#[test]
fn an_entry_that_is_set_aside_is_not_refreshed_so_prune_can_remove_it() {
    let temp = tempdir().expect("tempdir is created");
    let (off, source) = too_deep_for_the_store(temp.path());
    let on = off.clone().with_long_paths(LongPaths::On);
    let key = key("1.0.0");
    on.ensure(&key, &source, &Quiet).expect("it is cached");
    let stamp = on.entry_path(&key).join(".store/last-used");
    File::options()
        .write(true)
        .open(&stamp)
        .expect("last-used opens")
        .set_modified(SystemTime::now() - 40 * DAY)
        .expect("last-used is backdated");

    off.ensure(&key, &source, &Quiet)
        .expect_err("it no longer fits");
    let report = off.prune(&PrunePolicy::idle_for(30 * DAY));

    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert!(off.lookup(&key).is_none());
}

#[test]
fn a_refusal_that_no_longer_holds_is_forgotten() {
    let fixture = fixture();
    let key = key("1.0.0");
    let record = fixture.store.refusal_path(&key);
    refusal::write(&record, &Refusal::path_too_long(5)).expect("record is written");

    let ensured = fixture
        .store
        .ensure(&key, &fixture.source, &Quiet)
        .expect("a bundle that fits is cached");

    assert!(matches!(ensured.outcome, Outcome::Filled { .. }));
    assert!(!record.exists());
}

#[test]
fn prune_forgets_idle_refusals_and_clear_forgets_them_all() {
    let fixture = fixture();
    let old = fixture.store.refusal_path(&key("1.0.0"));
    let recent = fixture.store.refusal_path(&key("2.0.0"));
    for record in [&old, &recent] {
        refusal::write(record, &Refusal::path_too_long(300)).expect("record is written");
    }
    File::options()
        .write(true)
        .open(&old)
        .expect("record opens")
        .set_modified(SystemTime::now() - 40 * DAY)
        .expect("record is backdated");

    fixture.store.prune(&PrunePolicy::idle_for(30 * DAY));
    assert!(!old.exists());
    assert!(recent.exists());

    let mut dry_run = PrunePolicy::everything();
    dry_run.dry_run = true;
    fixture.store.prune(&dry_run);
    assert!(recent.exists());

    fixture.store.clear();
    assert!(!recent.exists());
}

#[test]
fn verify_tells_intact_entries_from_damaged_ones() {
    let fixture = fixture();
    let key = key("1.0.0");
    let ensured = fixture
        .store
        .ensure(&key, &fixture.source, &Quiet)
        .expect("entry is cached");
    let one = ensured.path.join("lib/a/one.py");
    assert_eq!(fixture.store.verify()[0].health, Health::Intact);

    fs::remove_file(&one).expect("file is removed");
    match &fixture.store.verify()[0].health {
        Health::Damaged(text) => assert!(text.contains("holds 3 files and 11 bytes"), "{text}"),
        other => panic!("a missing file should be reported, got {other:?}"),
    }

    write(&one, "one");
    assert_eq!(fixture.store.verify()[0].health, Health::Intact);

    write(&ensured.path.join("stray.txt"), "added later");
    assert!(matches!(
        fixture.store.verify()[0].health,
        Health::Damaged(_)
    ));
}

#[test]
fn verify_flags_unfinished_entries_and_spares_newer_ones() {
    let fixture = fixture();
    write(
        &fixture
            .store
            .entry_path(&key("1.0.0"))
            .join(".store/state.json"),
        r#"{"format": 1, "complete": false, "bytes": 1, "files": 1, "source": "x", "filled_at": 0, "created_by": "0.0.0"}"#,
    );
    crate::state::write_key(&fixture.store.entry_path(&key("1.0.0")), &key("1.0.0")).unwrap();
    write(
        &fixture
            .store
            .entry_path(&key("2.0.0"))
            .join(".store/state.json"),
        r#"{"format": 99, "complete": true, "bytes": 1, "files": 1, "source": "x", "filled_at": 0, "created_by": "9.9.9"}"#,
    );
    fs::create_dir_all(fixture.store.entry_path(&key("3.0.0"))).expect("bare directory");

    let health: Vec<Health> = fixture
        .store
        .verify()
        .into_iter()
        .map(|verdict| verdict.health)
        .collect();

    assert!(matches!(&health[0], Health::Damaged(text) if text.contains("never finished")));
    assert_eq!(health[1], Health::Newer(99));
    assert!(matches!(&health[2], Health::Damaged(text) if text.contains("no readable record")));
}

#[test]
fn open_existing_never_creates_a_store() {
    let temp = tempdir().expect("tempdir is created");
    let root = temp.path().join("store");

    assert!(Store::open_existing(&root)
        .expect("a missing store is not an error")
        .is_none());
    assert!(!root.exists(), "looking must not create the store");

    Store::open(&root).expect("store opens");
    assert!(Store::open_existing(&root)
        .expect("an existing store opens")
        .is_some());
}

#[test]
fn refusals_lists_what_does_not_fit_without_touching_the_record() {
    let temp = tempdir().expect("tempdir is created");
    let (store, source) = too_deep_for_the_store(temp.path());
    let key = key("1.0.0");
    assert!(store.refusals().is_empty());
    store
        .ensure(&key, &source, &Quiet)
        .expect_err("the entry does not fit");

    let listed = store.refusals();

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, key);
    assert!(matches!(
        listed[0].1,
        StoreError::PathTooLong {
            remembered: true,
            ..
        }
    ));
    assert!(store.refusal(&key).is_some());
    assert!(store.refusal_path(&key).exists());
}

#[cfg(unix)]
#[test]
fn symbolic_links_are_recreated_as_links() {
    let fixture = fixture();
    std::os::unix::fs::symlink("one.py", fixture.source.join("lib/a/link.py")).expect("symlink");
    let key = key("1.0.0");

    let ensured = fixture.store.ensure(&key, &fixture.source, &Quiet).unwrap();

    let link = ensured.path.join("lib/a/link.py");
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("one.py"));
}

#[cfg(windows)]
fn symlink_or_skip(make: impl FnOnce() -> std::io::Result<()>) {
    match make() {
        Ok(()) => {}
        // Creating links usually needs elevation or developer mode.
        Err(error) if matches!(error.raw_os_error(), Some(5) | Some(1314)) => {
            eprintln!("skipping: this account may not create symlinks: {error}");
        }
        Err(error) => panic!("symlink creation failed: {error}"),
    }
}

#[cfg(windows)]
#[test]
fn a_bundle_containing_symlinks_is_cached_completely() {
    // Windows plans a copy by following links and counting their targets,
    // and the copy materializes them as regular files. Guard that the
    // measurement of the staged copy agrees with the plan, so the fill is
    // not judged incomplete.
    let fixture = fixture();
    let mut links_created = false;
    symlink_or_skip(|| {
        std::os::windows::fs::symlink_file(
            fixture.source.join("lib/a/one.py"),
            fixture.source.join("lib/a/link.py"),
        )?;
        std::os::windows::fs::symlink_dir(
            fixture.source.join("lib/a/b"),
            fixture.source.join("lib/a/balias"),
        )?;
        links_created = true;
        Ok(())
    });
    if !links_created {
        return;
    }
    let key = key("1.0.0");

    let ensured = fixture
        .store
        .ensure(&key, &fixture.source, &Quiet)
        .expect("a bundle containing symlinks is cached");

    // The links were followed and copied as their targets.
    assert_eq!(
        fs::read_to_string(ensured.path.join("lib/a/link.py")).expect("link copied"),
        "one"
    );
    assert_eq!(
        fs::read_to_string(ensured.path.join("lib/a/balias/two.py")).expect("target copied"),
        "two two"
    );

    // The recorded state matches what the entry holds.
    let verdicts = fixture.store.verify();
    assert_eq!(verdicts.len(), 1);
    assert!(
        matches!(verdicts[0].health, Health::Intact),
        "{:?}",
        verdicts[0]
    );
}

#[cfg(unix)]
#[test]
fn file_permissions_survive_the_copy() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture();
    let tool = fixture.source.join("bin/tool");
    write(&tool, "#!/bin/sh\n");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod");

    let ensured = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap();

    let mode = fs::metadata(ensured.path.join("bin/tool"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
}

#[cfg(unix)]
#[test]
fn modified_times_survive_the_copy_even_for_read_only_files() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture();
    let module = fixture.source.join("lib/a/one.py");
    let long_ago = SystemTime::now() - 400 * DAY;
    File::options()
        .write(true)
        .open(&module)
        .expect("module opens")
        .set_modified(long_ago)
        .expect("time is set");
    fs::set_permissions(&module, fs::Permissions::from_mode(0o444)).expect("chmod");

    let ensured = fixture
        .store
        .ensure(&key("1.0.0"), &fixture.source, &Quiet)
        .unwrap();

    let copied = fs::metadata(ensured.path.join("lib/a/one.py"))
        .unwrap()
        .modified()
        .unwrap();
    let difference = match copied.duration_since(long_ago) {
        Ok(difference) => difference,
        Err(error) => error.duration(),
    };
    assert!(
        difference < Duration::from_secs(2),
        "the copy's time should match the original, but differs by {difference:?}"
    );
}
