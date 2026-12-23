use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::coordinate::{Coordinator, Promise};
use crate::error::{io_error, Result, StoreError};
use crate::fill;
use crate::key::EntryKey;
use crate::lock::{Lease, LockFile};
use crate::long_paths::LongPaths;
use crate::observer::Observer;
use crate::path_cap::{PathCap, PathLimit};
use crate::refusal::{self, Recorded, Refusal, REFUSED_DIR};
use crate::state::{
    self, is_kept, is_usable, last_used, read_state, touch_file, touch_last_used, unix_seconds,
    EntryState, STORE_FORMAT,
};

const STORE_FILE: &str = "store.json";
const BUNDLES_DIR: &str = "bundles";
const STAGING_DIR: &str = ".staging";
const TRASH_DIR: &str = ".trash";
const RECOVERY_DIR: &str = ".recovery";
const LOCKS_DIR: &str = "locks";
const GROUP_MARKER: &str = "group";

/// Staging and trash directories older than this belong to a dead process.
const ORPHAN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Free space kept in reserve beyond the size of a fill.
const SPACE_HEADROOM: u64 = 64 * 1024 * 1024;

/// Times `ensure` will start over when an entry is removed under it.
const ENSURE_ATTEMPTS: u32 = 3;

/// How often an envoy waiting on another's lock asks again.
const LOCK_POLL: Duration = Duration::from_millis(50);

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

type SourceValidator<'a> = dyn Fn(&Path) -> io::Result<()> + 'a;

#[derive(Clone, Copy)]
struct Development<'a> {
    fingerprint: &'a [u8],
    validate: &'a SourceValidator<'a>,
    source_identity: Option<&'a str>,
}

#[derive(Debug, Deserialize, Serialize)]
struct StoreMarker {
    format: u32,
    created_by: String,
}

/// How an entry came to be usable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// It was already cached.
    Hit,
    /// It was copied in just now.
    Filled {
        /// Files copied.
        files: u64,
        /// Bytes copied.
        bytes: u64,
        /// Time the fill took.
        elapsed: Duration,
    },
}

/// A cached entry ready to run from.
#[derive(Debug)]
pub struct Ensured {
    /// Root of the cached bundle; use this in place of the source path.
    pub path: PathBuf,
    /// Whether it was already cached or just filled.
    pub outcome: Outcome,
    /// Keeps prune away until dropped, or until the process exits.
    pub lease: Lease,
}

/// One entry found in the store.
#[derive(Clone, Debug)]
pub struct EntryInfo {
    /// The entry's identity.
    pub key: EntryKey,
    /// Where the entry lives.
    pub path: PathBuf,
    /// What the store recorded about it; `None` for a directory that has no
    /// readable record.
    pub state: Option<EntryState>,
    /// When it was last used.
    pub last_used: SystemTime,
    /// `true` when it carries a `keep` marker.
    pub keep: bool,
}

impl EntryInfo {
    /// Size recorded for the entry, in bytes.
    pub fn bytes(&self) -> u64 {
        self.state.as_ref().map_or(0, |state| state.bytes)
    }

    /// `true` when this envoy can run from the entry.
    pub fn usable(&self) -> bool {
        self.state.as_ref().is_some_and(is_usable)
    }
}

/// What [`Store::prune`] may remove.
#[derive(Clone, Debug)]
pub struct PrunePolicy {
    /// Entries unused for longer than this are removed.
    pub max_idle: Duration,
    /// When set, the least recently used entries are also removed until the
    /// store fits.
    pub max_bytes: Option<u64>,
    /// Remove entries even when they carry a `keep` marker.
    pub ignore_keep: bool,
    /// Report what would be removed without removing it.
    pub dry_run: bool,
    /// The time to measure idleness against.
    pub now: SystemTime,
}

impl PrunePolicy {
    /// Remove entries idle for longer than `max_idle`, with no size limit.
    pub fn idle_for(max_idle: Duration) -> Self {
        Self {
            max_idle,
            max_bytes: None,
            ignore_keep: false,
            dry_run: false,
            now: SystemTime::now(),
        }
    }

    /// Remove every entry that is not in use.
    pub fn everything() -> Self {
        Self {
            ignore_keep: true,
            ..Self::idle_for(Duration::ZERO)
        }
    }
}

/// What [`Store::prune`] did.
#[derive(Clone, Debug, Default)]
pub struct PruneReport {
    /// Entries removed (or that would be, in a dry run).
    pub removed: Vec<EntryKey>,
    /// Entries left because something is running from them.
    pub in_use: Vec<EntryKey>,
    /// Entries left because they could not be safely removed.
    pub failed: Vec<(EntryKey, String)>,
    /// Bytes recorded for the removed entries.
    pub freed_bytes: u64,
}

/// How an entry fared in [`Store::verify`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Health {
    /// What is on disk matches what was recorded when it was filled.
    Intact,
    /// Written by a newer envoy, so this one cannot judge it.
    Newer(u32),
    /// Something is wrong with it; the text says what.
    Damaged(String),
}

/// The result of checking one entry.
#[derive(Clone, Debug)]
pub struct Verdict {
    /// The entry that was checked.
    pub key: EntryKey,
    /// What was found.
    pub health: Health,
}

/// A name-addressed store of published bundles.
///
/// ```text
/// <root>/
///   store.json                         layout version
///   bundles/<ns>/<name>/<version>/     a bundle, ready to run
///     .store/                          state, last-used stamp, optional keep
///   locks/                             one lock file per entry
///   refused/                           entries known not to fit here
///   .staging/                          fills in progress
///   .trash/                            removals in progress
/// ```
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    /// What the machine allows for the length of a path, which the guard follows.
    long_paths: LongPaths,
    /// A lower limit a person asked for, which the guard follows as well.
    path_cap: PathCap,
    /// Shared by clones, so every thread using this store is coordinated.
    coordinator: Arc<Coordinator>,
}

impl Store {
    /// Upgrade an existing store after all older Envoy processes have stopped.
    ///
    /// Version aliases that already exist as separate directories are left
    /// untouched and must be resolved by the operator before retrying.
    pub fn upgrade(root: &Path, confirmed_quiescent: bool) -> Result<usize> {
        if !confirmed_quiescent {
            return Err(StoreError::UpgradeRequired {
                path: root.to_path_buf(),
            });
        }
        let marker_path = root.join(STORE_FILE);
        if !marker_path.is_file() {
            return Err(StoreError::DamagedStoreMarker { path: marker_path });
        }
        let upgrade_lock = LockFile::open(&root.join(LOCKS_DIR).join(".upgrade.lock"))?;
        if !upgrade_lock.try_exclusive()? {
            return Err(io_error(root)(io::Error::other(
                "another cache upgrade is in progress",
            )));
        }
        let text = fs::read_to_string(&marker_path).map_err(|error| {
            if error.kind() == io::ErrorKind::InvalidData {
                StoreError::DamagedStoreMarker {
                    path: marker_path.clone(),
                }
            } else {
                io_error(&marker_path)(error)
            }
        })?;
        let marker = parse_store_marker(&text, &marker_path)?;
        if marker.format > STORE_FORMAT {
            return Err(StoreError::UnsupportedFormat {
                path: root.to_path_buf(),
                found: marker.format,
                supported: STORE_FORMAT,
            });
        }
        if marker.format == STORE_FORMAT {
            return Ok(0);
        }
        if marker.format != 1 {
            return Err(io_error(&marker_path)(io::Error::other(format!(
                "cannot upgrade unknown store format {}",
                marker.format
            ))));
        }
        let mut moves = Vec::new();
        let mut keys = Vec::new();
        for namespace in checked_subdirectories(&root.join(BUNDLES_DIR))? {
            for name in checked_subdirectories(&namespace)? {
                for version in checked_subdirectories(&name)? {
                    let (Some(ns), Some(bundle), Some(ver)) =
                        (file_name(&namespace), file_name(&name), file_name(&version))
                    else {
                        continue;
                    };
                    let key = EntryKey::new(&ns, &bundle, &ver).map_err(|error| {
                        io_error(&version)(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("cannot safely upgrade this entry: {error}"),
                        ))
                    })?;
                    let destination = root.join(key.relative_dir());
                    if destination != version && path_is_occupied(&destination)? {
                        return Err(StoreError::CachePathConflict {
                            key: key.to_string(),
                            path: destination,
                        });
                    }
                    let needs_key = check_upgrade_bookkeeping(&version, &key)?;
                    if !check_upgrade_entry_state(&version)? {
                        return Err(io_error(&version)(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "entry has no readable state; inspect it before upgrading",
                        )));
                    }
                    if needs_key {
                        keys.push((version.clone(), key.clone()));
                    }
                    if destination != version {
                        moves.push((version, destination));
                    }
                }
            }
        }
        let refusal_root = root.join(REFUSED_DIR);
        let mut refusal_moves = Vec::new();
        match fs::read_dir(&refusal_root) {
            Ok(records) => {
                for record in records {
                    let record = record.map_err(io_error(&refusal_root))?;
                    if !record
                        .file_type()
                        .map_err(io_error(record.path()))?
                        .is_file()
                    {
                        continue;
                    }
                    let Some(name) = record.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let Some(key) = EntryKey::from_refusal_file_name(&name) else {
                        continue;
                    };
                    let destination = refusal_root.join(key.refusal_file_name());
                    if destination != record.path() {
                        if path_is_occupied(&destination)? {
                            return Err(StoreError::CachePathConflict {
                                key: key.to_string(),
                                path: destination,
                            });
                        }
                        refusal_moves.push((record.path(), destination));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(&refusal_root)(error)),
        }
        for (path, key) in &keys {
            write_upgrade_key(path, key)?;
        }
        for (from, to) in &moves {
            fs::rename(from, to).map_err(io_error(from))?;
        }
        for (from, to) in &refusal_moves {
            fs::rename(from, to).map_err(io_error(from))?;
        }
        let new_marker = StoreMarker {
            format: STORE_FORMAT,
            created_by: env!("CARGO_PKG_VERSION").to_string(),
        };
        let temp = root.join(format!(".store-upgrade-{}", unique_name()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(io_error(&temp))?;
        if let Err(error) =
            file.write_all(&serde_json::to_vec_pretty(&new_marker).expect("marker serializes"))
        {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err(io_error(&temp)(error));
        }
        drop(file);
        if let Err(error) = fs::rename(&temp, &marker_path) {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&marker_path)(error));
        }
        Ok(moves.len())
    }

    /// Open the store at `root`, creating it when it does not exist yet.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(io_error(&root))?;

        let marker_path = root.join(STORE_FILE);
        let text = match fs::read_to_string(&marker_path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                initialize_store_marker(&root, &marker_path)?
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(StoreError::DamagedStoreMarker { path: marker_path });
            }
            Err(error) => return Err(io_error(&marker_path)(error)),
        };
        let marker = parse_store_marker(&text, &marker_path)?;
        if marker.format > STORE_FORMAT {
            return Err(StoreError::UnsupportedFormat {
                path: root,
                found: marker.format,
                supported: STORE_FORMAT,
            });
        }
        if marker.format < STORE_FORMAT {
            return Err(StoreError::UpgradeRequired { path: root });
        }

        Ok(Self {
            root,
            long_paths: LongPaths::detect(),
            path_cap: PathCap::from_environment(),
            coordinator: Arc::default(),
        })
    }

    /// Keep to what `long_paths` allows instead of what this machine reports.
    ///
    /// A store reads the machine's setting when it is opened. This is for a
    /// caller that knows better, and for tests, which must not depend on the
    /// machine they run on.
    pub fn with_long_paths(mut self, long_paths: LongPaths) -> Self {
        self.long_paths = long_paths;
        self
    }

    /// Return what the store allows for the length of a path.
    pub fn long_paths(&self) -> LongPaths {
        self.long_paths
    }

    /// Keep to `cap` instead of what `ENVOY_CACHE_MAX_PATH` says.
    ///
    /// Like [`Store::with_long_paths`], this is for a caller that knows better
    /// and for tests.
    pub fn with_path_cap(mut self, cap: PathCap) -> Self {
        self.path_cap = cap;
        self
    }

    /// Return the lower limit on the length of a path that was asked for, which
    /// applies besides what the machine allows.
    pub fn path_cap(&self) -> &PathCap {
        &self.path_cap
    }

    /// Open the store at `root` only if it already exists.
    ///
    /// Looking at a store must not create one, so read-only commands use this.
    pub fn open_existing(root: impl Into<PathBuf>) -> Result<Option<Self>> {
        let root = root.into();
        if !root.join(STORE_FILE).is_file() {
            if has_existing_store_data(&root)? {
                let marker = root.join(STORE_FILE);
                return Err(StoreError::DamagedStoreMarker { path: marker });
            }
            return Ok(None);
        }
        Self::open(root).map(Some)
    }

    /// Return the store's root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return where an entry lives, whether or not it is cached.
    pub fn entry_path(&self, key: &EntryKey) -> PathBuf {
        self.root.join(key.relative_dir())
    }

    fn locks_dir(&self) -> PathBuf {
        self.root.join(LOCKS_DIR)
    }

    fn staging_dir(&self) -> PathBuf {
        self.root.join(STAGING_DIR)
    }

    fn trash_dir(&self) -> PathBuf {
        self.root.join(TRASH_DIR)
    }

    fn refused_dir(&self) -> PathBuf {
        self.root.join(REFUSED_DIR)
    }

    pub(crate) fn refusal_path(&self, key: &EntryKey) -> PathBuf {
        self.refused_dir().join(key.refusal_file_name())
    }

    pub(crate) fn lock_for(&self, key: &EntryKey) -> Result<LockFile> {
        LockFile::open(&self.locks_dir().join(key.lock_file_name()))
    }

    fn lock_tree(&self) -> Result<LockFile> {
        let lock = LockFile::open(&self.locks_dir().join(".tree.lock"))?;
        while !lock.try_exclusive()? {
            thread::sleep(LOCK_POLL);
        }
        Ok(lock)
    }

    fn lock_tree_shared(&self) -> Result<LockFile> {
        let lock = LockFile::open(&self.locks_dir().join(".tree.lock"))?;
        while !lock.try_shared()? {
            thread::sleep(LOCK_POLL);
        }
        Ok(lock)
    }

    fn group_paths(&self, key: &EntryKey) -> Vec<(PathBuf, String)> {
        let mut parts = key.name().split(':');
        let Some(first) = parts.next() else {
            return Vec::new();
        };
        let mut current = self
            .root
            .join(BUNDLES_DIR)
            .join(key.namespace())
            .join(first);
        let mut identity = format!("{}:{first}", key.namespace());
        parts
            .map(|part| {
                current.push(part);
                identity.push(':');
                identity.push_str(part);
                (current.clone(), identity.clone())
            })
            .collect()
    }

    fn group_marker(path: &Path) -> PathBuf {
        path.join(state::STATE_DIR).join(GROUP_MARKER)
    }

    fn group_identity(path: &Path) -> Option<String> {
        let metadata = path.join(state::STATE_DIR);
        if !fs::symlink_metadata(&metadata).ok()?.file_type().is_dir() {
            return None;
        }
        let mut files = fs::read_dir(&metadata).ok()?;
        let marker = files.next()?.ok()?;
        if marker.file_name() != GROUP_MARKER || files.next().is_some() {
            return None;
        }
        if !fs::symlink_metadata(marker.path())
            .ok()?
            .file_type()
            .is_file()
        {
            return None;
        }
        fs::read_to_string(marker.path()).ok()
    }

    fn check_groups(&self, key: &EntryKey) -> Result<()> {
        for (path, identity) in self.group_paths(key) {
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(source) => return Err(io_error(&path)(source)),
                Ok(metadata) => {
                    if !metadata.file_type().is_dir()
                        || Self::group_identity(&path).is_none_or(|stored| {
                            !self.same_group_identity(&path, &stored, &identity)
                        })
                    {
                        return Err(StoreError::CachePathConflict {
                            key: key.to_string(),
                            path,
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn same_group_identity(&self, path: &Path, stored: &str, expected: &str) -> bool {
        if stored == expected {
            return true;
        }
        if !stored.eq_ignore_ascii_case(expected) {
            return false;
        }
        let mut stored_path = PathBuf::from(BUNDLES_DIR);
        stored_path.extend(stored.split(':'));
        let Ok(expected_path) = path.strip_prefix(&self.root) else {
            return false;
        };
        same_directory(&self.root, &stored_path, expected_path)
    }

    fn contains_nested_metadata(directory: &Path) -> io::Result<bool> {
        let mut pending = vec![directory.to_path_buf()];
        while let Some(current) = pending.pop() {
            for entry in fs::read_dir(current)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() && entry.file_name() != state::STATE_DIR {
                    let path = entry.path();
                    if path.join(state::STATE_DIR).exists() {
                        return Ok(true);
                    }
                    pending.push(path);
                }
            }
        }
        Ok(false)
    }

    fn remove_empty_groups(&self, key: &EntryKey) -> Result<()> {
        for (group, _) in self.group_paths(key).into_iter().rev() {
            if !Self::group_marker(&group).is_file() {
                break;
            }
            let children = fs::read_dir(&group).map_err(io_error(&group))?;
            let mut only_metadata = true;
            for entry in children {
                if entry.map_err(io_error(&group))?.file_name() != state::STATE_DIR {
                    only_metadata = false;
                    break;
                }
            }
            if !only_metadata {
                break;
            }
            let metadata = group.join(state::STATE_DIR);
            let mut files = fs::read_dir(&metadata).map_err(io_error(&metadata))?;
            let first = files.next().transpose().map_err(io_error(&metadata))?;
            let second = files.next().transpose().map_err(io_error(&metadata))?;
            let only_marker = match (first, second) {
                (Some(entry), None) => entry.file_name() == GROUP_MARKER,
                _ => false,
            };
            if !only_marker {
                break;
            }
            self.discard(&group)?;
        }
        Ok(())
    }

    /// Return the state of a cached entry, or `None` if it is not cached.
    ///
    /// Does not touch the entry's last-used stamp, so looking is free.
    pub fn lookup(&self, key: &EntryKey) -> Option<EntryState> {
        self.check_groups(key).ok()?;
        let entry = self.entry_path(key);
        if fs::symlink_metadata(Self::group_marker(&entry)).is_ok()
            || state::read_key(&entry).as_ref() != Some(key)
        {
            return None;
        }
        read_state(&entry).filter(is_usable)
    }

    /// Refuse a cached entry that would not be let in now.
    ///
    /// The limit on path length can fall after an entry was filled: Windows
    /// long paths turned off, a cap set, or a cache that roams to a machine
    /// without long paths. Programs that do not support long paths could not
    /// open its deepest files, so it is set aside like an entry that never
    /// fitted. It stays on disk, and because a refused entry is not refreshed,
    /// prune removes it once nobody has used it for the idle period.
    ///
    /// Says so once. The first refusal is recorded, so later runs stay quiet,
    /// and when several envoys meet the entry together only the one that
    /// creates the record is told it is new. A run that finds the entry fits
    /// again forgets the record, so a later fall is said once more.
    fn check_still_fits(&self, key: &EntryKey, state: &EntryState) -> Result<()> {
        // An entry filled before the depth was recorded passed the fixed limit then.
        let Some(longest) = state.longest else {
            return Ok(());
        };
        let longest = usize::try_from(longest).unwrap_or(usize::MAX);

        match self.check_path_budget(key, longest, false) {
            Ok(()) => {
                // Where nothing limits paths there is no note to forget, and
                // looking for one would cost a file operation on every run.
                if self.path_limit().is_some() {
                    let _ = fs::remove_file(self.refusal_path(key));
                }
                Ok(())
            }
            Err(mut error) => {
                let recorded =
                    refusal::write_new(&self.refusal_path(key), &Refusal::path_too_long(longest));
                if let StoreError::PathTooLong { remembered, .. } = &mut error {
                    *remembered = recorded == Recorded::AlreadyThere;
                }
                Err(error)
            }
        }
    }

    /// Make `key` available locally, copying it from `source` when needed.
    ///
    /// A cached entry is returned as it is, with no walk and no hashing. On a
    /// miss the entry is copied into a staging directory next to the store and
    /// renamed into place, so a reader never sees a partial entry. Envoys that
    /// want the same entry at once take turns: one fills, the rest wait and
    /// then reuse it.
    ///
    /// The returned [`Lease`] keeps [`Store::prune`] away until it is dropped.
    pub fn ensure(
        &self,
        key: &EntryKey,
        source: &Path,
        observer: &dyn Observer,
    ) -> Result<Ensured> {
        self.ensure_internal(key, source, observer, None, None)
    }

    /// Cache a mutable development Bundle, requiring its source on every run.
    pub fn ensure_development(
        &self,
        key: &EntryKey,
        source: &Path,
        observer: &dyn Observer,
        validate_source: &SourceValidator<'_>,
    ) -> Result<Ensured> {
        self.ensure_internal(key, source, observer, Some(validate_source), None)
    }

    /// Cache a development Bundle and persist its physical source identity.
    pub fn ensure_development_identified(
        &self,
        key: &EntryKey,
        source: &Path,
        observer: &dyn Observer,
        source_identity: &str,
        validate_source: &SourceValidator<'_>,
    ) -> Result<Ensured> {
        self.ensure_internal(
            key,
            source,
            observer,
            Some(validate_source),
            Some(source_identity),
        )
    }

    /// Return the recorded physical source identity of a usable development entry.
    pub fn development_source_identity(&self, key: &EntryKey) -> Option<String> {
        self.lookup(key)?;
        state::read_dev_source_identity(&self.entry_path(key))
    }

    fn ensure_internal(
        &self,
        key: &EntryKey,
        source: &Path,
        observer: &dyn Observer,
        validate_source: Option<&SourceValidator<'_>>,
        source_identity: Option<&str>,
    ) -> Result<Ensured> {
        let _turn = self.coordinator.take_turn(key);
        let lock = self.lock_for(key)?;
        let mut filled = None;
        let mut announced = false;
        let _development_turn = if validate_source.is_some() {
            let turn = LockFile::open(
                &self
                    .locks_dir()
                    .join(".development")
                    .join(key.lock_file_name()),
            )?;
            while !turn.try_exclusive()? {
                announce(&mut announced, key, observer);
                thread::sleep(LOCK_POLL);
            }
            Some(turn)
        } else {
            None
        };

        'attempt: for _ in 0..ENSURE_ATTEMPTS {
            let (source_fingerprint, source_stamp) = if let Some(validate) = validate_source {
                read_dev_marker(key, source)?;
                validate(source).map_err(io_error(source))?;
                let stamp =
                    crate::dev_fingerprint::source_stamp(source).map_err(io_error(source))?;
                let fingerprint =
                    crate::dev_fingerprint::fingerprint(source).map_err(io_error(source))?;
                (Some(fingerprint), Some(stamp))
            } else {
                (None, None)
            };
            let development = source_fingerprint.as_deref().zip(validate_source).map(
                |(fingerprint, validate)| Development {
                    fingerprint,
                    validate,
                    source_identity,
                },
            );
            // Reading needs only a shared lock, so many envoys can run from
            // one entry together.
            while !lock.try_shared()? {
                announce(&mut announced, key, observer);
                thread::sleep(LOCK_POLL);
            }
            let (cached, existing) = {
                let _tree = self.lock_tree_shared()?;
                self.check_groups(key)?;
                let entry = self.entry_path(key);
                check_entry_identity(&entry, key)?;
                (self.lookup(key), path_is_occupied(&entry)?)
            };
            let current = cached.as_ref().is_some_and(|cached_state| {
                source_fingerprint.as_ref().is_none_or(|fingerprint| {
                    let entry = self.entry_path(key);
                    state::read_dev_fingerprint(&entry).as_ref() == Some(fingerprint)
                        && source_identity.is_none_or(|identity| {
                            state::read_dev_source_identity(&entry).as_deref() == Some(identity)
                                && Path::new(&cached_state.source) == source
                        })
                })
            });
            if let (Some(state), true) = (cached.as_ref(), current) {
                self.check_still_fits(key, state)?;
                if let Some(stamp) = &source_stamp {
                    validate_source.expect("development validator")(source)
                        .map_err(io_error(source))?;
                    if crate::dev_fingerprint::source_stamp(source).map_err(io_error(source))?
                        != *stamp
                    {
                        return Err(StoreError::MutableSourceChanged {
                            key: key.to_string(),
                        });
                    }
                }
                touch_last_used(&self.entry_path(key), SystemTime::now());
                return Ok(Ensured {
                    path: self.entry_path(key),
                    outcome: filled.unwrap_or(Outcome::Hit),
                    lease: lock.into_lease(),
                });
            }
            lock.unlock()?;

            if validate_source.is_some() && existing && !lock.try_exclusive()? {
                return Err(StoreError::MutableInUse {
                    key: key.to_string(),
                });
            }
            if validate_source.is_some() && existing {
                filled = Some(self.fill(key, source, observer, development)?);
                lock.unlock()?;
                continue;
            }

            // A lock cannot be upgraded in place, so fill under a fresh
            // exclusive one and check again: another envoy may have won.
            //
            // This waits by asking again rather than by blocking. A lease on
            // an entry lasts as long as the command running from it, and on
            // some systems a blocked request for the exclusive lock is passed
            // over by every reader that comes after it, so it would wait for
            // that command to end. Once the entry turns up there is nothing to
            // fill: go back and read it.
            while !lock.try_exclusive()? {
                if self.lookup(key).is_some() {
                    continue 'attempt;
                }
                announce(&mut announced, key, observer);
                thread::sleep(LOCK_POLL);
            }
            if self.lookup(key).is_none() {
                filled = Some(self.fill(key, source, observer, development)?);
            }
            lock.unlock()?;
        }

        Err(StoreError::Io {
            path: self.entry_path(key),
            source: io::Error::other("the entry kept disappearing while it was being cached"),
        })
    }

    fn fill(
        &self,
        key: &EntryKey,
        source: &Path,
        observer: &dyn Observer,
        development: Option<Development<'_>>,
    ) -> Result<Outcome> {
        // An entry already found not to fit costs nothing to refuse again.
        if development.is_none() {
            if let Some(error) = self.remembered_refusal(key) {
                return Err(error);
            }
        }

        if !source.is_dir() {
            return Err(StoreError::InvalidSource {
                key: key.to_string(),
                path: source.to_path_buf(),
            });
        }

        let started = Instant::now();
        let plan = fill::plan(source).map_err(io_error(source))?;
        if let Err(error) = self.check_path_budget(key, plan.longest, false) {
            self.remember_refusal(key, plan.longest);
            return Err(error);
        }
        if development.is_some() {
            let _ = fs::remove_file(self.refusal_path(key));
        }
        let _room = self.promise_room(key, &plan)?;

        self.clean_orphans();
        observer.started(key, plan.files.len() as u64, plan.bytes);

        let staging = self.new_staging_path();
        let outcome = self.fill_into(key, source, &staging, &plan, observer, development);
        if outcome.is_err() {
            fill::remove_tree(&staging);
        }
        observer.finished(key, started.elapsed());

        outcome.map(|(files, bytes)| Outcome::Filled {
            files,
            bytes,
            elapsed: started.elapsed(),
        })
    }

    fn fill_into(
        &self,
        key: &EntryKey,
        source: &Path,
        staging: &Path,
        plan: &fill::Plan,
        observer: &dyn Observer,
        development: Option<Development<'_>>,
    ) -> Result<(u64, u64)> {
        fill::copy_plan(source, staging, plan, key, observer)?;

        let expected_files = plan.files.len() as u64;
        let (found_files, found_bytes) = fill::measure(staging).map_err(io_error(staging))?;
        if found_files != expected_files || found_bytes != plan.bytes {
            return Err(StoreError::Incomplete {
                key: key.to_string(),
                expected_files,
                expected_bytes: plan.bytes,
                found_files,
                found_bytes,
            });
        }
        state::write_state(
            staging,
            &EntryState {
                format: STORE_FORMAT,
                complete: true,
                bytes: plan.bytes,
                files: expected_files,
                source: source.display().to_string(),
                filled_at: unix_seconds(SystemTime::now()),
                created_by: env!("CARGO_PKG_VERSION").to_string(),
                longest: Some(plan.longest as u64),
            },
        )?;
        state::write_key(staging, key)?;
        if let Some(development) = development {
            state::write_dev_fingerprint(staging, development.fingerprint)?;
            if let Some(identity) = development.source_identity {
                state::write_dev_source_identity(staging, identity)?;
            }
        }
        fill::apply_directory_permissions(source, staging, plan)?;
        if let Some(development) = development {
            (development.validate)(source).map_err(io_error(source))?;
            let staged = crate::dev_fingerprint::fingerprint(staging).map_err(io_error(staging))?;
            let current = crate::dev_fingerprint::fingerprint(source).map_err(io_error(source))?;
            if staged != development.fingerprint || current != development.fingerprint {
                return Err(StoreError::MutableSourceChanged {
                    key: key.to_string(),
                });
            }
        }

        self.publish(key, staging)?;
        Ok((expected_files, plan.bytes))
    }

    /// Move a finished staging directory into place.
    fn publish(&self, key: &EntryKey, staging: &Path) -> Result<()> {
        self.publish_with(key, staging, fill::remove_tree)
    }

    pub(crate) fn publish_with(
        &self,
        key: &EntryKey,
        staging: &Path,
        delete: impl FnOnce(&Path),
    ) -> Result<()> {
        let _tree = self.lock_tree()?;
        self.check_groups(key)?;
        for (group, identity) in self.group_paths(key) {
            if !group.exists() {
                let staging = self.stage_group(&identity)?;
                let result = (|| {
                    if let Some(parent) = group.parent() {
                        fs::create_dir_all(parent).map_err(io_error(parent))?;
                    }
                    fill::rename_with_retry(&staging, &group).map_err(io_error(&group))
                })();
                if result.is_err() {
                    fill::remove_tree(&staging);
                }
                result?;
            }
        }
        let entry = self.entry_path(key);
        if Self::group_marker(&entry).is_file() {
            return Err(StoreError::CachePathConflict {
                key: key.to_string(),
                path: entry,
            });
        }

        // We hold the entry's exclusive lock, so anything already here is a
        // leftover: a partial directory, or one this envoy cannot read.
        check_entry_identity(&entry, key)?;
        let retired = if entry.exists() {
            if read_state(&entry).is_none()
                && Self::contains_nested_metadata(&entry).map_err(io_error(&entry))?
            {
                return Err(StoreError::CachePathConflict {
                    key: key.to_string(),
                    path: entry,
                });
            }
            let keep = state::state_dir(&entry).join("keep");
            match fs::symlink_metadata(&keep) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let destination = state::state_dir(staging).join("keep");
                    fs::copy(&keep, &destination).map_err(io_error(&keep))?;
                }
                Ok(_) => {
                    return Err(io_error(&keep)(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "keep marker is not a regular file",
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(&keep)(error)),
            }
            Some(self.move_to_recovery(&entry)?)
        } else {
            None
        };

        let result = (|| {
            if let Some(parent) = entry.parent() {
                fs::create_dir_all(parent).map_err(io_error(parent))?;
            }
            fill::rename_with_retry(staging, &entry).map_err(io_error(&entry))
        })();
        if let Err(error) = result {
            if let Some(retired) = &retired {
                let rollback = restore_retired(retired, &entry);
                if let Err(restore_error) = rollback {
                    return Err(io_error(&entry)(io::Error::other(format!(
                        "publication failed: {error}; previous entry is preserved at {} \
                         because restoration failed: {restore_error}",
                        retired.display()
                    ))));
                }
            }
            return Err(error);
        }
        let retired = if let Some(retired) = retired {
            Some(self.move_to_trash(&retired).map_err(|error| {
                io_error(&retired)(io::Error::other(format!(
                    "the replacement was published, but the previous copy could not be moved \
                     to trash and remains here: {error}"
                )))
            })?)
        } else {
            None
        };
        drop(_tree);
        if let Some(retired) = retired {
            delete(&retired);
        }
        Ok(())
    }

    pub(crate) fn stage_group(&self, identity: &str) -> Result<PathBuf> {
        let parent = self.staging_dir();
        fs::create_dir_all(&parent).map_err(io_error(&parent))?;
        let staging = loop {
            let candidate = self.new_staging_path();
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error(&candidate)(error)),
            }
        };
        let result = (|| {
            let metadata = staging.join(state::STATE_DIR);
            fs::create_dir(&metadata).map_err(io_error(&metadata))?;
            let marker = Self::group_marker(&staging);
            fs::write(&marker, identity).map_err(io_error(&marker))
        })();
        if let Err(error) = result {
            fill::remove_tree(&staging);
            return Err(error);
        }
        Ok(staging)
    }

    /// Move a directory out of the way, then delete it.
    fn discard(&self, directory: &Path) -> Result<()> {
        let target = self.move_to_trash(directory)?;
        fill::remove_tree(&target);
        Ok(())
    }

    fn move_to_trash(&self, directory: &Path) -> Result<PathBuf> {
        self.move_to_retired(directory, &self.trash_dir())
    }

    fn move_to_recovery(&self, directory: &Path) -> Result<PathBuf> {
        self.move_to_retired(directory, &self.root.join(RECOVERY_DIR))
    }

    fn move_to_retired(&self, directory: &Path, parent: &Path) -> Result<PathBuf> {
        fs::create_dir_all(parent).map_err(io_error(parent))?;
        let target = loop {
            let candidate = parent.join(unique_name());
            if !path_is_occupied(&candidate)? {
                break candidate;
            }
        };
        fill::rename_with_retry(directory, &target).map_err(io_error(directory))?;
        Ok(target)
    }

    fn new_staging_path(&self) -> PathBuf {
        self.staging_dir().join(unique_name())
    }

    /// The longest path the store creates, or `None` where nothing limits it.
    fn path_limit(&self) -> Option<PathLimit> {
        self.path_cap.apply(self.long_paths)
    }

    /// Fail when the entry's longest path would not fit under the store root.
    ///
    /// The limit is measured where an entry finally lives, because that is
    /// where other programs open files. A staging path is only ever used by the
    /// store, and the standard library gives it the long-path prefix, so it may
    /// be longer.
    fn check_path_budget(&self, key: &EntryKey, longest: usize, remembered: bool) -> Result<()> {
        let Some(limit) = self.path_limit() else {
            return Ok(());
        };

        // A depth read from a damaged state file may be anything.
        let needed = self
            .entry_path(key)
            .as_os_str()
            .len()
            .saturating_add(1)
            .saturating_add(longest);
        if needed > limit.characters {
            return Err(StoreError::PathTooLong {
                key: key.to_string(),
                needed,
                limit: limit.characters,
                capped: limit.capped,
                root: self.root.clone(),
                remembered,
            });
        }
        Ok(())
    }

    /// Return the refusal recorded for `key` if it still holds.
    ///
    /// The record holds only the longest path in the source, so it is checked
    /// again against where the store is now. A record that no longer holds is
    /// deleted and the entry is planned afresh.
    fn remembered_refusal(&self, key: &EntryKey) -> Option<StoreError> {
        let path = self.refusal_path(key);
        let record = refusal::read(&path)?;

        match self.check_path_budget(key, record.longest, true) {
            Err(error) => {
                touch_file(&path, SystemTime::now());
                Some(error)
            }
            Ok(()) => {
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    fn remember_refusal(&self, key: &EntryKey, longest: usize) {
        let path = self.refusal_path(key);
        if let Err(error) = refusal::write(&path, &Refusal::path_too_long(longest)) {
            tracing::debug!(entry = %key, "Could not record that the entry does not fit: {error}");
        }
    }

    /// Why `key` cannot be cached here, when an earlier run found that and it
    /// still holds, or when the entry that is cached no longer fits.
    ///
    /// Only reads: the record is neither refreshed nor removed.
    pub fn refusal(&self, key: &EntryKey) -> Option<StoreError> {
        let longest = match refusal::read(&self.refusal_path(key)) {
            Some(record) => record.longest,
            // An entry that fitted when it was filled may not fit now, before
            // any run has said so.
            None => usize::try_from(self.lookup(key)?.longest?).unwrap_or(usize::MAX),
        };
        self.check_path_budget(key, longest, true).err()
    }

    /// Every refusal that still holds, ordered by identity.
    ///
    /// That includes a cached entry that no longer fits, which the first run to
    /// meet it records: it is a refusal from the moment the limit falls.
    pub fn refusals(&self) -> Vec<(EntryKey, StoreError)> {
        let root = self.refused_dir();
        let mut paths = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(directory) = pending.pop() {
            if let Ok(records) = fs::read_dir(directory) {
                for record in records.flatten() {
                    if let Ok(kind) = record.file_type() {
                        if kind.is_dir() {
                            pending.push(record.path());
                        } else if kind.is_file() {
                            paths.push(record.path());
                        }
                    }
                }
            }
        }
        let mut found: Vec<(EntryKey, StoreError)> = paths
            .into_iter()
            .filter_map(|path| {
                let key = EntryKey::from_refusal_path(path.strip_prefix(&root).ok()?)?;
                let error = self.refusal(&key)?;
                Some((key, error))
            })
            .collect();

        for info in self.list() {
            if found.iter().all(|(key, _)| *key != info.key) {
                if let Some(error) = self.refusal(&info.key) {
                    found.push((info.key, error));
                }
            }
        }

        found.sort_by_key(|(key, _)| key.to_string());
        found
    }

    /// Check every entry against what was recorded when it was filled.
    ///
    /// This catches an entry whose fill never finished and files that were
    /// deleted, added or resized since. It does not read file contents.
    pub fn verify(&self) -> Vec<Verdict> {
        self.list()
            .into_iter()
            .map(|info| Verdict {
                health: check_entry(&info),
                key: info.key,
            })
            .collect()
    }

    /// Promise the volume's free space to this fill until it ends.
    ///
    /// Fills running together each see the whole of it, so a fill waits for
    /// the others when the space only suffices for one at a time.
    fn promise_room(&self, key: &EntryKey, plan: &fill::Plan) -> Result<Promise> {
        let needed = plan.bytes.saturating_add(SPACE_HEADROOM);
        self.coordinator
            .promise(plan.bytes, needed, || fs4::available_space(&self.root).ok())
            .map_err(|available| StoreError::InsufficientSpace {
                key: key.to_string(),
                path: self.root.clone(),
                needed,
                available,
            })
    }

    /// Delete staging and trash directories a dead process left behind.
    fn clean_orphans(&self) {
        self.clean_orphans_older_than(ORPHAN_AGE);
    }

    pub(crate) fn clean_orphans_older_than(&self, age: Duration) {
        for directory in [self.staging_dir(), self.trash_dir()] {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|elapsed| elapsed >= age);
                if old {
                    fill::remove_tree(&entry.path());
                }
            }
        }
    }

    /// List every entry in the store, ordered by identity.
    pub fn list(&self) -> Vec<EntryInfo> {
        let mut entries = Vec::new();

        for namespace in subdirectories(&self.root.join(BUNDLES_DIR)) {
            for name in subdirectories(&namespace) {
                let (Some(namespace_name), Some(bundle_name)) =
                    (file_name(&namespace), file_name(&name))
                else {
                    continue;
                };
                Self::list_versions(
                    &self.root,
                    &namespace_name,
                    &bundle_name,
                    &name,
                    &mut entries,
                );
            }
        }

        entries.sort_by_key(|entry| entry.key.to_string());
        entries
    }

    fn list_versions(
        root: &Path,
        namespace: &str,
        name: &str,
        directory: &Path,
        entries: &mut Vec<EntryInfo>,
    ) {
        for version in subdirectories(directory) {
            let Some(version_name) = file_name(&version) else {
                continue;
            };
            if version_name == state::STATE_DIR {
                continue;
            }
            if Self::group_identity(&version).is_some() {
                Self::list_versions(
                    root,
                    namespace,
                    &format!("{name}:{version_name}"),
                    &version,
                    entries,
                );
                continue;
            }
            let Ok(path_key) = EntryKey::new(namespace, name, &version_name) else {
                continue;
            };
            let key = state::read_key(&version)
                .filter(|stored| same_cache_location(root, stored, &path_key))
                .unwrap_or(path_key);
            let mut state = read_state(&version);
            let newer = state
                .as_ref()
                .is_some_and(|value| value.format > STORE_FORMAT);
            if !newer
                && (fs::symlink_metadata(Self::group_marker(&version)).is_ok()
                    || state.is_some() && state::read_key(&version).as_ref() != Some(&key))
            {
                state = None;
            }
            entries.push(EntryInfo {
                last_used: last_used(&version, state.as_ref()),
                keep: is_kept(&version),
                path: version,
                state,
                key,
            });
        }
    }

    /// Remove entries the policy allows, skipping any that are in use.
    ///
    /// An entry is in use while an envoy holds a [`Lease`] on it, and on
    /// Windows also while any process has a file open inside it. Records of
    /// refused entries that nothing has consulted for as long are forgotten
    /// too, so a policy that removes everything leaves no trace.
    pub fn prune(&self, policy: &PrunePolicy) -> PruneReport {
        self.clean_orphans();
        if !policy.dry_run {
            refusal::forget_idle(&self.refused_dir(), policy.now, policy.max_idle);
        }

        let mut doomed = Vec::new();
        let mut survivors = Vec::new();
        for info in self.list() {
            let idle = policy
                .now
                .duration_since(info.last_used)
                .is_ok_and(|age| age > policy.max_idle);
            let newer_format = info
                .state
                .as_ref()
                .is_some_and(|state| state.format > STORE_FORMAT);
            let protected = (info.keep && !policy.ignore_keep) || newer_format;

            if idle && !protected {
                doomed.push(info);
            } else {
                survivors.push(info);
            }
        }

        if let Some(limit) = policy.max_bytes {
            survivors.sort_by_key(|info| info.last_used);
            let mut total: u64 = survivors.iter().map(EntryInfo::bytes).sum();
            let mut index = 0;
            while total > limit && index < survivors.len() {
                let candidate = &survivors[index];
                let protected = (candidate.keep && !policy.ignore_keep)
                    || candidate
                        .state
                        .as_ref()
                        .is_some_and(|state| state.format > STORE_FORMAT);
                if protected {
                    index += 1;
                } else {
                    total = total.saturating_sub(candidate.bytes());
                    doomed.push(survivors.remove(index));
                }
            }
        }

        let mut report = PruneReport::default();
        for info in doomed {
            if policy.dry_run {
                report.freed_bytes += info.bytes();
                report.removed.push(info.key);
                continue;
            }
            match self.remove_entry(&info) {
                Ok(true) => {
                    report.freed_bytes += info.bytes();
                    report.removed.push(info.key);
                }
                Ok(false) => report.in_use.push(info.key),
                Err(error) => {
                    tracing::debug!(entry = %info.key, "Could not remove entry: {error}");
                    report.failed.push((info.key, error.to_string()));
                }
            }
        }

        report
    }

    /// Remove every entry that is not in use.
    pub fn clear(&self) -> PruneReport {
        self.prune(&PrunePolicy::everything())
    }

    /// Remove one entry if nothing is using it. Returns `false` when it is
    /// in use.
    fn remove_entry(&self, info: &EntryInfo) -> Result<bool> {
        self.remove_entry_with(info, fill::remove_tree)
    }

    pub(crate) fn remove_entry_with(
        &self,
        info: &EntryInfo,
        delete: impl FnOnce(&Path),
    ) -> Result<bool> {
        let lock = self.lock_for(&info.key)?;
        if !lock.try_exclusive()? {
            return Ok(false);
        }

        let _tree = self.lock_tree()?;
        self.check_groups(&info.key)?;
        if Self::group_marker(&info.path).is_file() {
            return Err(StoreError::CachePathConflict {
                key: info.key.to_string(),
                path: info.path.clone(),
            });
        }
        let state = read_state(&info.path);
        if let Some(state) = state.as_ref().filter(|state| state.format > STORE_FORMAT) {
            return Err(StoreError::UnsupportedFormat {
                path: info.path.clone(),
                found: state.format,
                supported: STORE_FORMAT,
            });
        }
        let stored_key = state::read_key(&info.path);
        if stored_key.as_ref().is_some_and(|key| key != &info.key)
            || (state
                .as_ref()
                .is_some_and(|state| state.format <= STORE_FORMAT)
                && stored_key.is_none())
        {
            return Err(StoreError::CachePathConflict {
                key: info.key.to_string(),
                path: info.path.clone(),
            });
        }
        if read_state(&info.path).is_none()
            && Self::contains_nested_metadata(&info.path).map_err(io_error(&info.path))?
        {
            return Err(StoreError::CachePathConflict {
                key: info.key.to_string(),
                path: info.path.clone(),
            });
        }

        // On Windows the rename fails while a process has a file open inside
        // the entry, which also marks it as in use.
        let removed = match self.move_to_trash(&info.path) {
            Ok(path) => Some(path),
            Err(StoreError::Io { source, .. }) if source.kind() != io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if removed.is_some() {
            if let Err(error) = self.remove_empty_groups(&info.key) {
                tracing::warn!(entry = %info.key, "Could not remove empty cache groups: {error}");
            }
        }

        drop(_tree);
        lock.unlock()?;
        if let Some(path) = removed {
            delete(&path);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub(crate) fn restore_retired(retired: &Path, entry: &Path) -> io::Result<()> {
    match path_is_occupied(entry) {
        Ok(true) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "the original path is occupied",
        )),
        Ok(false) => fill::rename_with_retry(retired, entry),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
}

fn check_upgrade_bookkeeping(entry: &Path, key: &EntryKey) -> Result<bool> {
    let metadata_dir = state::state_dir(entry);
    let directory = fs::symlink_metadata(&metadata_dir).map_err(io_error(&metadata_dir))?;
    if !directory.file_type().is_dir() {
        return Err(io_error(&metadata_dir)(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry bookkeeping is not a regular directory",
        )));
    }
    let state_path = metadata_dir.join("state.json");
    match fs::symlink_metadata(&state_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io_error(&state_path)(io::Error::new(
                io::ErrorKind::InvalidData,
                "entry state is not a regular file",
            )))
        }
        Err(error) => return Err(io_error(&state_path)(error)),
    }
    let key_path = metadata_dir.join("key.json");
    match fs::symlink_metadata(&key_path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(io_error(&key_path)(error)),
        Ok(metadata) if metadata.file_type().is_file() => {
            if state::read_key(entry).as_ref() == Some(key) {
                Ok(false)
            } else {
                Err(StoreError::CachePathConflict {
                    key: key.to_string(),
                    path: key_path,
                })
            }
        }
        Ok(_) => Err(io_error(&key_path)(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry key is not a regular file",
        ))),
    }
}

fn write_upgrade_key(entry: &Path, key: &EntryKey) -> Result<()> {
    if !check_upgrade_bookkeeping(entry, key)? {
        return Ok(());
    }
    let metadata = state::state_dir(entry);
    let destination = metadata.join("key.json");
    let (temporary, mut file) = loop {
        let path = metadata.join(format!(".key-upgrade-{}", unique_name()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(&path)(error)),
        }
    };
    let written = file.write_all(&state::key_bytes(key));
    drop(file);
    let result = written
        .map_err(io_error(&temporary))
        .and_then(|()| fs::hard_link(&temporary, &destination).map_err(io_error(&destination)));
    if let Err(error) = fs::remove_file(&temporary) {
        tracing::warn!(path = %temporary.display(), "Could not remove temporary upgrade key: {error}");
    }
    result
}

fn check_upgrade_entry_state(entry: &Path) -> Result<bool> {
    let path = state::state_dir(entry).join("state.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(&path)(error)),
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| io_error(&path)(io::Error::new(io::ErrorKind::InvalidData, error)))?;
    let format = value
        .get("format")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            io_error(&path)(io::Error::new(
                io::ErrorKind::InvalidData,
                "entry state has no valid format",
            ))
        })?;
    if format > u64::from(STORE_FORMAT) {
        if let Ok(found) = u32::try_from(format) {
            return Err(StoreError::UnsupportedFormat {
                path: entry.to_path_buf(),
                found,
                supported: STORE_FORMAT,
            });
        }
        return Err(io_error(&path)(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("entry uses unsupported format {format}"),
        )));
    }
    if read_state(entry).is_none() {
        return Err(io_error(&path)(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry state cannot be safely upgraded",
        )));
    }
    Ok(true)
}

fn parse_store_marker(text: &str, path: &Path) -> Result<StoreMarker> {
    serde_json::from_str(text).map_err(|_| StoreError::DamagedStoreMarker {
        path: path.to_path_buf(),
    })
}

fn path_is_occupied(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(path)(error)),
    }
}

fn has_existing_store_data(root: &Path) -> Result<bool> {
    for name in [BUNDLES_DIR, REFUSED_DIR] {
        if path_is_occupied(&root.join(name))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn initialize_store_marker(root: &Path, marker_path: &Path) -> Result<String> {
    let lock = LockFile::open(&root.join(LOCKS_DIR).join(".initialize.lock"))?;
    while !lock.try_exclusive()? {
        thread::sleep(LOCK_POLL);
    }
    match fs::read_to_string(marker_path) {
        Ok(text) => return Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(StoreError::DamagedStoreMarker {
                path: marker_path.to_path_buf(),
            });
        }
        Err(error) => return Err(io_error(marker_path)(error)),
    }
    if has_existing_store_data(root)? {
        return Err(StoreError::DamagedStoreMarker {
            path: marker_path.to_path_buf(),
        });
    }
    let marker = StoreMarker {
        format: STORE_FORMAT,
        created_by: env!("CARGO_PKG_VERSION").to_string(),
    };
    let text = serde_json::to_string_pretty(&marker).expect("marker serializes");
    let (temp, mut file) = loop {
        let path = root.join(format!(".store-initialize-{}", unique_name()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(&path)(error)),
        }
    };
    let result = file.write_all(text.as_bytes());
    drop(file);
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        return Err(io_error(&temp)(error));
    }
    if let Err(error) = fs::rename(&temp, marker_path) {
        let _ = fs::remove_file(&temp);
        return Err(io_error(marker_path)(error));
    }
    Ok(text)
}

fn check_entry_identity(entry: &Path, key: &EntryKey) -> Result<()> {
    let group = Store::group_marker(entry);
    match fs::symlink_metadata(&group) {
        Ok(_) => {
            return Err(StoreError::CachePathConflict {
                key: key.to_string(),
                path: entry.to_path_buf(),
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&group)(error)),
    }
    let existing = read_state(entry);
    if let Some(state) = &existing {
        if state.format > STORE_FORMAT {
            return Err(StoreError::UnsupportedFormat {
                path: entry.to_path_buf(),
                found: state.format,
                supported: STORE_FORMAT,
            });
        }
    }
    let stored_key = state::read_key(entry);
    let unidentified = if stored_key.is_none() {
        match fs::symlink_metadata(entry) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(io_error(entry)(error)),
        }
    } else {
        false
    };
    if stored_key.as_ref().is_some_and(|stored| stored != key) || unidentified {
        return Err(StoreError::CachePathConflict {
            key: key.to_string(),
            path: entry.to_path_buf(),
        });
    }
    Ok(())
}

fn same_cache_location(root: &Path, first: &EntryKey, second: &EntryKey) -> bool {
    if first == second {
        return true;
    }
    same_directory(root, &first.relative_dir(), &second.relative_dir())
}

fn same_directory(root: &Path, first_path: &Path, second_path: &Path) -> bool {
    if !first_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&second_path.to_string_lossy())
    {
        return false;
    }
    let mut candidate = root.to_path_buf();
    for component in first_path.components() {
        candidate.push(component);
        if !fs::symlink_metadata(&candidate).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            return false;
        }
    }
    fs::canonicalize(candidate)
        .ok()
        .zip(fs::canonicalize(root.join(second_path)).ok())
        .is_some_and(|(first, second)| first == second)
}

/// Tell the observer once that this envoy is waiting on another.
fn announce(announced: &mut bool, key: &EntryKey, observer: &dyn Observer) {
    if !*announced {
        *announced = true;
        observer.waiting(key);
    }
}

fn read_dev_marker(key: &EntryKey, source: &Path) -> Result<()> {
    let path = source.join(".bundle");
    let bytes = fs::read(&path).map_err(io_error(&path))?;
    let data: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| io_error(&path)(io::Error::other(error)))?;
    if data.get("version").and_then(serde_json::Value::as_str) != Some("dev") {
        return Err(StoreError::MutableSourceVersionChanged {
            key: key.to_string(),
            path,
        });
    }
    Ok(())
}

fn check_entry(info: &EntryInfo) -> Health {
    let Some(state) = info.state.as_ref() else {
        return Health::Damaged("it has no readable record of having been filled".to_string());
    };
    if state.format > STORE_FORMAT {
        return Health::Newer(state.format);
    }
    if !is_usable(state) {
        return Health::Damaged("its fill never finished".to_string());
    }

    match fill::measure(&info.path) {
        Ok((files, bytes)) if files == state.files && bytes == state.bytes => Health::Intact,
        Ok((files, bytes)) => Health::Damaged(format!(
            "it was filled with {} files and {} bytes, but holds {files} files and {bytes} bytes",
            state.files, state.bytes
        )),
        Err(error) => Health::Damaged(format!("it could not be read: {error}")),
    }
}

fn unique_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{:x}{:x}{:x}",
        std::process::id(),
        nanos,
        STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn checked_subdirectories(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(path)(error)),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error(path))?;
        if !entry.file_type().map_err(io_error(entry.path()))?.is_dir() {
            return Err(io_error(entry.path())(io::Error::new(
                io::ErrorKind::InvalidData,
                "unrecognized cache entry; inspect it before upgrading",
            )));
        }
        directories.push(entry.path());
    }
    directories.sort();
    Ok(directories)
}

fn subdirectories(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut directories: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_dir()))
        .map(|entry| entry.path())
        .collect();
    directories.sort();
    directories
}

fn file_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}
