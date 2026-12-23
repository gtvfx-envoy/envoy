//! Runs published bundles from the local store.
//!
//! This is where [`envoy_store`] meets the rest of envoy. It reads the caching
//! settings, works out which bundles a command needs, copies those into the
//! store the first time, and swaps their roots for the local copies.
//!
//! Only a command that is about to run copies anything. Listing, inspecting,
//! and diagnosing read bundle metadata from the share and leave it there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

pub use envoy_store::settings::{parse_switch, CACHE_ROOT_VAR, CACHE_SETTING, CACHE_VAR};
pub use envoy_store::{
    format_bytes, EntryInfo, Health, LongPaths, PathCap, ProgressPrinter, PrunePolicy, PruneReport,
    Store, Verdict,
};
use envoy_store::{EntryKey, Lease, Observer, Outcome, StoreError};

use crate::commands::CommandRegistry;
use crate::discovery::{is_published_bundle, Bundle, BundleInfo, BUNDLE_CHECKOUT, BUNDLE_DEV};
use crate::runtime::collect_env_files;
use crate::user_config::{config_root, UserConfig};

/// Days an entry may sit unused before prune removes it.
pub const CACHE_MAX_IDLE_DAYS_VAR: &str = "ENVOY_CACHE_MAX_IDLE_DAYS";

/// Size the store may grow to before the least recently used entries go, such
/// as `500GB`. Unset means no limit.
pub const CACHE_MAX_SIZE_VAR: &str = "ENVOY_CACHE_MAX_SIZE";

/// Days of disuse before an entry is removed, unless configured otherwise.
pub const DEFAULT_MAX_IDLE_DAYS: u64 = 30;

/// Bundles copied into the store at once.
///
/// The files of every copy share one set of threads, so this does not raise the
/// number of files in flight. It lets one bundle's directory walk and its many
/// small files overlap another's large ones, which is where a first run spent
/// its time when bundles went one after another.
const PARALLEL_FILLS: usize = 4;

/// Prune runs on an ordinary command at most this often.
const PRUNE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// File in the store root whose modified time records the last background prune.
const LAST_PRUNE_FILE: &str = "last-prune";

/// Everything that decides whether and where bundles are cached.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheSettings {
    /// Whether bundles are cached at all.
    pub enabled: bool,
    /// What decided `enabled`, for diagnostics.
    pub enabled_by: &'static str,
    /// Directory holding the store.
    pub root: PathBuf,
    /// Entries unused for longer than this are pruned.
    pub max_idle: Duration,
    /// Size above which the least recently used entries are pruned.
    pub max_bytes: Option<u64>,
    /// Whether an ordinary run may prune in the background.
    pub prune: bool,
}

impl CacheSettings {
    /// Resolve the settings from the environment and, unless
    /// `use_user_config` is `false`, the user config.
    ///
    /// Caching is on unless something turns it off. In order: the
    /// [`CACHE_VAR`] variable, the legacy `ENVOY_DISABLE_BUNDLE_CACHE`
    /// variable, then the `cache` user setting. The store root comes from
    /// [`CACHE_ROOT_VAR`], the legacy `ENVOY_BUNDLE_CACHE` variable, the
    /// `bundle_cache_dir` user setting, then `~/.envoy/cache`.
    pub fn resolve(use_user_config: bool) -> Self {
        let user_config = use_user_config.then(|| UserConfig::load(None));
        Self::resolve_with(
            |name| std::env::var(name).ok(),
            user_config.as_ref(),
            config_root(),
        )
    }

    /// [`CacheSettings::resolve`] with the environment and config supplied.
    pub fn resolve_with(
        env: impl Fn(&str) -> Option<String>,
        user_config: Option<&UserConfig>,
        config_root: PathBuf,
    ) -> Self {
        let location = envoy_store::settings::resolve(
            &env,
            &|key| {
                user_config
                    .and_then(|config| config.get(key))
                    .map(str::to_string)
            },
            &config_root,
        );
        let non_empty = |name: &str| env(name).filter(|value| !value.trim().is_empty());

        let max_idle_days = non_empty(CACHE_MAX_IDLE_DAYS_VAR)
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_IDLE_DAYS);

        Self {
            enabled: location.enabled,
            enabled_by: location.enabled_by,
            root: location.root,
            max_idle: Duration::from_secs(max_idle_days * 24 * 60 * 60),
            max_bytes: non_empty(CACHE_MAX_SIZE_VAR)
                .as_deref()
                .and_then(parse_size),
            prune: true,
        }
    }

    /// The same settings with caching switched on or off by an explicit
    /// request, such as a command-line flag.
    #[must_use]
    pub fn with_enabled(mut self, enabled: Option<bool>, requested_by: &'static str) -> Self {
        if let Some(enabled) = enabled {
            self.enabled = enabled;
            self.enabled_by = requested_by;
        }
        self
    }

    /// The same settings with the store in `root`, when one is given.
    #[must_use]
    pub fn with_root(mut self, root: Option<PathBuf>) -> Self {
        if let Some(root) = root {
            self.root = root;
        }
        self
    }

    /// The same settings with background pruning allowed or not.
    #[must_use]
    pub fn with_prune(mut self, prune: bool) -> Self {
        self.prune = prune;
        self
    }

    /// The prune policy these settings describe.
    pub fn prune_policy(&self) -> PrunePolicy {
        PrunePolicy {
            max_bytes: self.max_bytes,
            ..PrunePolicy::idle_for(self.max_idle)
        }
    }
}

/// Parse a size such as `500GB`, `20 MB`, or a plain number of bytes.
pub fn parse_size(value: &str) -> Option<u64> {
    let value = value.trim().to_ascii_lowercase();
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == ' ');
    let unit = value[digits.len()..].trim();

    let multiplier: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    digits.trim().parse::<u64>().ok()?.checked_mul(multiplier)
}

/// Open the store the settings describe, or `None` when caching is off or the
/// store cannot be used. Bundles then load from their source paths.
pub fn open_store(settings: &CacheSettings) -> Option<Store> {
    if !settings.enabled {
        return None;
    }

    match Store::open(&settings.root) {
        Ok(store) => Some(store),
        Err(error) => {
            tracing::warn!(
                cache_root = %settings.root.display(),
                "Bundle caching is unavailable, so bundles load from their source paths: {error}"
            );
            None
        }
    }
}

/// Leases held until the process exits, so prune never removes a bundle an
/// envoy is running from. The operating system releases them on exit.
static LEASES: Mutex<Vec<Lease>> = Mutex::new(Vec::new());

fn hold(lease: Lease) {
    LEASES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .push(lease);
}

/// Return the roots of the bundles that must be on local disk for
/// `command_name` to run.
///
/// A bundle is needed when it supplies an environment file the command loads
/// (every bundle's `global_env.json` counts), or when it defines the command.
/// Bundles that do nothing for this command are not worth copying.
pub fn contributing_roots(
    registry: &CommandRegistry,
    command_name: &str,
    env_override: Option<&str>,
    bundles: &[BundleInfo],
) -> HashSet<PathBuf> {
    let env_source = env_override.unwrap_or(command_name);
    let mut roots = HashSet::new();

    if let Ok(env_files) = collect_env_files(env_source, registry, Some(bundles)) {
        for env_file in env_files {
            let owner = BundleInfo::owner_of_path(bundles, &env_file);
            if let Some(owner) = owner {
                if owner.env_file_needs_bundle(&env_file) {
                    roots.insert(owner.root.clone());
                }
            }
        }
    }

    for name in [command_name, env_source] {
        let defining_root = registry
            .get(name)
            .and_then(|command| command.envoy_env_dir.as_deref())
            .and_then(Path::parent);
        if let Some(root) = defining_root {
            roots.insert(root.to_path_buf());
        }
    }

    roots
}

/// Replace the root of each published bundle in `needed` with its cached copy,
/// copying it into the store first when it is not there yet.
///
/// Anything that cannot be cached stays where it is: a checkout, a bundle that
/// is not needed, a bundle whose marker has no usable version, or one the
/// store failed to copy. Immutable bundles fall back to their source; a
/// mutable development bundle that cannot be cached returns an error.
pub fn cache_bundles(
    bundles: Vec<BundleInfo>,
    needed: &HashSet<PathBuf>,
    store: &Store,
    observer: &dyn Observer,
) -> crate::error::Result<Vec<BundleInfo>> {
    let published = published_roots(&bundles, needed);
    let (bundles, leases) = cache_published(bundles, &published, store, observer)?;
    for cached_lease in leases {
        hold(cached_lease.lease);
    }
    Ok(bundles)
}

/// The roots among `needed` that belong to published bundles, the only ones
/// the store can hold.
fn published_roots(bundles: &[BundleInfo], needed: &HashSet<PathBuf>) -> HashSet<PathBuf> {
    bundles
        .iter()
        .filter(|bundle| {
            needed.contains(&bundle.root)
                && !bundle.is_metadata_only()
                && (bundle.dev_source().is_some() || is_published_bundle(&bundle.root))
        })
        .map(|bundle| bundle.root.clone())
        .collect()
}

struct CachedLease {
    original: PathBuf,
    cached: PathBuf,
    lease: Lease,
}

fn cache_published(
    bundles: Vec<BundleInfo>,
    published: &HashSet<PathBuf>,
    store: &Store,
    observer: &dyn Observer,
) -> crate::error::Result<(Vec<BundleInfo>, Vec<CachedLease>)> {
    let results = in_parallel(bundles, PARALLEL_FILLS, |bundle| {
        if published.contains(&bundle.root) {
            let original_root = bundle.root.clone();
            let offered = offer(bundle, store, observer);
            if offered.mutable {
                if let Err(Stay::Failed(reason) | Stay::NotCacheable(reason)) = &offered.result {
                    return Err(crate::error::EnvoyError::EnvironmentBuild(format!(
                        "Could not cache {}: {reason}",
                        offered.label
                    )));
                }
            }
            Ok((offered.bundle, offered.lease, original_root))
        } else {
            let original_root = bundle.root.clone();
            Ok((bundle, None, original_root))
        }
    });
    let mut bundles = Vec::with_capacity(results.len());
    let mut leases = Vec::new();
    for result in results {
        let (bundle, lease, original_root) = result?;
        if let Some(lease) = lease {
            leases.push(CachedLease {
                original: original_root,
                cached: bundle.root.clone(),
                lease,
            });
        }
        bundles.push(bundle);
    }
    Ok((bundles, leases))
}

/// Run `work` on every item with up to `workers` at once, and return the
/// results in the order the items came in.
///
/// An item that takes long does not hold up the ones behind it: each worker
/// takes the next item as soon as it is free.
fn in_parallel<T, R>(items: Vec<T>, workers: usize, work: impl Fn(T) -> R + Sync) -> Vec<R>
where
    T: Send,
    R: Send,
{
    let workers = workers.min(items.len());
    if workers <= 1 {
        return items.into_iter().map(work).collect();
    }

    let waiting: Vec<Mutex<Option<T>>> = items
        .into_iter()
        .map(|item| Mutex::new(Some(item)))
        .collect();
    let done: Vec<Mutex<Option<R>>> = waiting.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(slot) = waiting.get(index) else {
                    break;
                };
                let item = slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .expect("each item is taken once");
                let result = work(item);
                *done[index].lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            });
        }
    });

    done.into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .expect("every item was worked on")
        })
        .collect()
}

const NO_MARKER: &str = "it has no .bundle marker (a checkout or an unpublished bundle)";
const NO_VERSION: &str = "its .bundle marker states no version";

/// What happened when a bundle was offered to the store.
struct Offered {
    /// The bundle to run: its cached copy, or the original when it stayed.
    bundle: BundleInfo,
    /// `namespace:name@version`, or `namespace:name` when there is no version.
    label: String,
    result: Result<Outcome, Stay>,
    lease: Option<Lease>,
    mutable: bool,
}

/// Why a bundle stayed where it is.
enum Stay {
    /// It is never cached, for this reason.
    NotCacheable(String),
    /// The store could not take it. The reason was already reported.
    Failed(String),
}

/// Report a bundle that stays where it is.
///
/// An observer that draws progress shows the message itself, so it cannot land
/// inside the line on screen while other copies run. Otherwise it is logged.
fn warn(observer: &dyn Observer, bndlid: &str, message: String) {
    if !observer.warning(&message) {
        tracing::warn!(bundle_id = %bndlid, "{message}");
    }
}

fn same_existing_path(first: &Path, second: &Path) -> bool {
    first == second
        || std::fs::canonicalize(first)
            .ok()
            .zip(std::fs::canonicalize(second).ok())
            .is_some_and(|(first, second)| first == second)
}

fn offer(bundle: BundleInfo, store: &Store, observer: &dyn Observer) -> Offered {
    let bndlid = bundle.bndlid();

    let version = bundle.current_cache_version();
    let mutable = version == BUNDLE_DEV;
    if version == BUNDLE_CHECKOUT {
        tracing::debug!(bundle_id = %bndlid, "Not cached: {NO_VERSION}");
        return Offered {
            bundle,
            label: bndlid,
            result: Err(Stay::NotCacheable(NO_VERSION.to_string())),
            lease: None,
            mutable,
        };
    }
    let key = match EntryKey::new(&bundle.namespace, &bundle.name, &version) {
        Ok(key) => key,
        Err(error) => {
            tracing::debug!(bundle_id = %bndlid, "Not cached: {error}");
            return Offered {
                bundle,
                label: bndlid,
                result: Err(Stay::NotCacheable(error.to_string())),
                lease: None,
                mutable,
            };
        }
    };
    let label = key.to_string();

    let mut source_identity = bundle.source_identity().to_string();
    let mut development_source =
        mutable.then(|| bundle.dev_source().unwrap_or(&bundle.root).to_path_buf());
    if let Some(source) = development_source.as_mut() {
        let cached_path = store.entry_path(&key);
        if same_existing_path(&bundle.root, &cached_path) {
            let Some(state) = store.lookup(&key) else {
                return Offered {
                    bundle,
                    label,
                    result: Err(Stay::Failed(
                        "cached development Bundle has no readable source record".to_string(),
                    )),
                    lease: None,
                    mutable,
                };
            };
            let Some(identity) = store.development_source_identity(&key) else {
                return Offered {
                    bundle,
                    label,
                    result: Err(Stay::Failed(
                        "cached development Bundle has no recorded source identity".to_string(),
                    )),
                    lease: None,
                    mutable,
                };
            };
            source_identity = identity;
            *source = PathBuf::from(state.source);
        }
        let store_bundles = store.root().join("bundles");
        let source_path = std::fs::canonicalize(&*source).unwrap_or_else(|_| source.clone());
        let cache_path =
            std::fs::canonicalize(&store_bundles).unwrap_or_else(|_| store_bundles.clone());
        if source.as_os_str().is_empty() || source_path.starts_with(&cache_path) {
            return Offered {
                bundle,
                label,
                result: Err(Stay::Failed(
                    "cached development Bundle has no separate source".to_string(),
                )),
                lease: None,
                mutable,
            };
        }
    }
    let ensured = if let Some(source) = &development_source {
        store.ensure_development_identified(&key, source, observer, &source_identity, &|source| {
            let current = Bundle::new(source, None)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            if current.bndlid() != source_identity || current.version() != BUNDLE_DEV {
                return Err(std::io::Error::other(
                    "development Bundle identity or version changed",
                ));
            }
            Ok(())
        })
    } else {
        store.ensure(&key, &bundle.root, observer)
    };
    match ensured {
        Ok(ensured) => {
            if let Outcome::Filled { elapsed, bytes, .. } = ensured.outcome {
                observer.cached(&key, bytes, elapsed);
            }
            Offered {
                bundle: bundle
                    .at_cached_root(ensured.path, development_source)
                    .with_source_identity(source_identity),
                label,
                result: Ok(ensured.outcome),
                lease: Some(ensured.lease),
                mutable,
            }
        }
        Err(error) => {
            if mutable {
                return Offered {
                    bundle,
                    label,
                    result: Err(Stay::Failed(error.to_string())),
                    lease: None,
                    mutable,
                };
            }
            match error {
                // Reported on an earlier run; the bundle still runs from its source.
                StoreError::PathTooLong {
                    remembered: true, ..
                } => tracing::debug!(
                    bundle_id = %bndlid,
                    "Not cached, loads from {}: {error}",
                    bundle.root.display()
                ),
                StoreError::PathTooLong { capped, .. } => warn(
                    observer,
                    &bndlid,
                    format!(
                        "Could not cache {key}, so it loads from {}: {error}. {}",
                        bundle.root.display(),
                        path_too_long_advice(store.long_paths(), capped)
                    ),
                ),
                _ => warn(
                    observer,
                    &bndlid,
                    format!(
                        "Could not cache {key}, so it loads from {}: {error}",
                        bundle.root.display()
                    ),
                ),
            }
            Offered {
                bundle,
                label,
                result: Err(Stay::Failed(error.to_string())),
                lease: None,
                mutable,
            }
        }
    }
}

/// What to say after a "does not fit" warning so that the person can act on it.
///
/// `capped` is whether `ENVOY_CACHE_MAX_PATH` set the limit. It holds the limit
/// down whatever Windows allows, so turning on long paths would not help.
fn path_too_long_advice(long_paths: LongPaths, capped: bool) -> &'static str {
    if long_paths.can_be_raised() && !capped {
        "A shorter cache directory, set with ENVOY_CACHE_ROOT, would fit it, and so would turning \
on Windows long paths (see 'Long paths on Windows' in the team administration guide)"
    } else {
        "A shorter cache directory, set with ENVOY_CACHE_ROOT, would fit it"
    }
}

/// What [`warm`] did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WarmReport {
    /// Bundles copied in just now, as `namespace:name@version`.
    pub filled: Vec<String>,
    /// Bytes copied in just now.
    pub filled_bytes: u64,
    /// Bundles that were already in the store.
    pub already_cached: usize,
    /// Bundles the store could not take, with why.
    pub failed: Vec<(String, String)>,
    /// Bundles that are never cached, such as checkouts, with why.
    pub not_cacheable: Vec<(String, String)>,
}

/// Copy every published bundle in `bundles` into the store ahead of time.
///
/// This is what `envoy --noop` and `envoy cache warm` do, so a first real run
/// finds everything already local.
pub fn warm(bundles: &[BundleInfo], store: &Store, observer: &dyn Observer) -> WarmReport {
    let offers = in_parallel(bundles.to_vec(), PARALLEL_FILLS, |bundle| {
        if bundle.is_metadata_only() {
            let version = Bundle::from_info(bundle.clone()).version();
            let bndlid = bundle.bndlid();
            let source = crate::compiled_stack::identity(&bundle);
            return match source {
                Ok(Some((id, source_version))) if id == bndlid && source_version == version => {
                    Ok(offer(bundle, store, observer))
                }
                source => {
                    let reason = match source {
                        Ok(None) => "Bundle source unavailable or published marker missing".into(),
                        Ok(Some(_)) => "Bundle source identity or version changed".into(),
                        Err(error) => format!("Bundle source unavailable or invalid: {error}"),
                    };
                    Ok(Offered {
                        bundle,
                        label: format!("{bndlid}@{version}"),
                        result: Err(Stay::Failed(reason)),
                        lease: None,
                        mutable: false,
                    })
                }
            };
        }
        if bundle.dev_source().is_some() || is_published_bundle(&bundle.root) {
            Ok(offer(bundle, store, observer))
        } else {
            Err(bundle.bndlid())
        }
    });

    let mut report = WarmReport::default();
    for offered in offers {
        let offered = match offered {
            Ok(offered) => offered,
            Err(bndlid) => {
                report.not_cacheable.push((bndlid, NO_MARKER.to_string()));
                continue;
            }
        };
        match offered.result {
            Ok(Outcome::Hit) => report.already_cached += 1,
            Ok(Outcome::Filled { bytes, .. }) => {
                report.filled.push(offered.label);
                report.filled_bytes += bytes;
            }
            Err(Stay::NotCacheable(reason)) if offered.mutable => {
                report.failed.push((offered.label, reason));
            }
            Err(Stay::NotCacheable(reason)) => report.not_cacheable.push((offered.label, reason)),
            Err(Stay::Failed(reason)) => report.failed.push((offered.label, reason)),
        }
    }

    report
}

/// Published snapshot entries omitted from the recovered Bundle list.
pub fn missing_published_snapshot_bundles(
    unavailable: &[String],
    bundles: &[BundleInfo],
) -> Vec<String> {
    unavailable
        .iter()
        .filter(|label| {
            label.rsplit_once('@').is_some_and(|(id, version)| {
                !bundles.iter().any(|bundle| {
                    bundle.bndlid() == id && Bundle::from_info(bundle.clone()).version() == version
                })
            })
        })
        .cloned()
        .collect()
}

/// How a bundle stands with the store, for `--diagnose` and `envoy cache`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Standing {
    /// A usable copy is in the store.
    Cached,
    /// It can be cached and has not been yet.
    NotCachedYet,
    /// The store refused it earlier and would again, for this reason.
    Refused(String),
    /// It is never cached, for this reason.
    NotCacheable(String),
}

/// Work out how `bundle` stands with `store`, without copying or creating
/// anything. Pass `None` when the store does not exist yet.
pub fn standing(bundle: &BundleInfo, store: Option<&Store>) -> Standing {
    if bundle.dev_source().is_none() && !is_published_bundle(&bundle.root) {
        return Standing::NotCacheable(NO_MARKER.to_string());
    }
    let version = Bundle::from_info(bundle.clone()).version();
    if version == BUNDLE_CHECKOUT {
        return Standing::NotCacheable(NO_VERSION.to_string());
    }
    let key = match EntryKey::new(&bundle.namespace, &bundle.name, &version) {
        Ok(key) => key,
        Err(error) => return Standing::NotCacheable(error.to_string()),
    };

    let Some(store) = store else {
        return Standing::NotCachedYet;
    };
    // A refusal comes first: a copy that no longer fits the limit is cached but not served.
    if let Some(error) = store.refusal(&key) {
        Standing::Refused(error.to_string())
    } else if store.lookup(&key).is_some() {
        Standing::Cached
    } else {
        Standing::NotCachedYet
    }
}

/// The local copy of a published bundle, when the store holds one.
///
/// Nothing is copied and the bundle's source is never read, so this works
/// when the share it came from cannot be reached.
pub fn cached_copy(
    store: &Store,
    namespace: &str,
    name: &str,
    version: &str,
) -> Option<BundleInfo> {
    let key = EntryKey::new(namespace, name, version).ok()?;
    let state = store.lookup(&key)?;
    let path = store.entry_path(&key);
    let bundle = BundleInfo::new(path.clone(), name.to_string(), namespace.to_string());
    if version == BUNDLE_DEV {
        let identity = store.development_source_identity(&key)?;
        Some(
            bundle
                .at_cached_root(path, Some(PathBuf::from(state.source)))
                .with_source_identity(identity),
        )
    } else {
        Some(bundle)
    }
}

/// Load the registry for a caller that is about to run `command`, with the
/// bundles it needs coming from the local store.
///
/// This is `envoy COMMAND` for in-process callers such as the Python API.
/// Callers that only look at a command should use
/// [`load_registry`](crate::runtime::load_registry) directly, so that looking
/// never copies anything.
pub fn load_registry_for_run(
    bundle_roots: Option<&[String]>,
    commands_file: Option<&Path>,
    command: &str,
    env_override: Option<&str>,
) -> crate::error::Result<(CommandRegistry, Option<Vec<BundleInfo>>)> {
    load_registry_for_run_with(
        bundle_roots,
        commands_file,
        command,
        env_override,
        &CacheSettings::resolve(true),
    )
}

/// A registry and Bundle leases held until environment construction succeeds.
pub struct LeasedRegistry {
    /// The registry assembled from the selected Bundle roots.
    pub registry: CommandRegistry,
    /// The Bundle roots used by the registry.
    pub bundles: Option<Vec<BundleInfo>>,
    leases: Vec<Lease>,
}

impl LeasedRegistry {
    /// Retain the leases for the lifetime of the process.
    pub fn retain_leases(self) {
        for lease in self.leases {
            hold(lease);
        }
    }

    fn into_retained(self) -> (CommandRegistry, Option<Vec<BundleInfo>>) {
        for lease in self.leases {
            hold(lease);
        }
        (self.registry, self.bundles)
    }
}

/// Load a registry while retaining cache leases only for this result.
///
/// Dropping the result releases its leases. After successfully preparing an
/// environment, call [`LeasedRegistry::retain_leases`] to keep its paths valid.
pub fn load_registry_for_run_leased(
    bundle_roots: Option<&[String]>,
    commands_file: Option<&Path>,
    command: &str,
    env_override: Option<&str>,
) -> crate::error::Result<LeasedRegistry> {
    let settings = CacheSettings::resolve(true);
    let snapshots = settings.enabled.then_some(settings.root.as_path());
    let (registry, bundles) =
        crate::runtime::load_registry_with_snapshots(bundle_roots, commands_file, None, snapshots)?;
    cache_for_command_leased(registry, bundles, command, env_override, &settings)
}

/// [`load_registry_for_run`] with the caching settings supplied.
pub fn load_registry_for_run_with(
    bundle_roots: Option<&[String]>,
    commands_file: Option<&Path>,
    command: &str,
    env_override: Option<&str>,
    settings: &CacheSettings,
) -> crate::error::Result<(CommandRegistry, Option<Vec<BundleInfo>>)> {
    let snapshots = settings.enabled.then_some(settings.root.as_path());
    let (registry, bundles) =
        crate::runtime::load_registry_with_snapshots(bundle_roots, commands_file, None, snapshots)?;
    cache_for_command(registry, bundles, command, env_override, settings)
}

/// Run the bundles `command_name` needs from the local store.
///
/// Returns the registry and bundles to run with. They are returned unchanged
/// when caching is off or nothing needed caching. If the store cannot be
/// opened, immutable bundles remain at their sources; a required development
/// bundle returns an error. Runs needing only checkouts and unpublished
/// bundles do not create the store.
pub fn cache_for_command(
    registry: CommandRegistry,
    bundles: Option<Vec<BundleInfo>>,
    command_name: &str,
    env_override: Option<&str>,
    settings: &CacheSettings,
) -> crate::error::Result<(CommandRegistry, Option<Vec<BundleInfo>>)> {
    cache_for_command_leased(registry, bundles, command_name, env_override, settings)
        .map(LeasedRegistry::into_retained)
}

/// Cache a command's Bundles while keeping leases scoped to the result.
pub fn cache_for_command_leased(
    registry: CommandRegistry,
    bundles: Option<Vec<BundleInfo>>,
    command_name: &str,
    env_override: Option<&str>,
    settings: &CacheSettings,
) -> crate::error::Result<LeasedRegistry> {
    let Some(bundle_list) = bundles else {
        return Ok(LeasedRegistry {
            registry,
            bundles: None,
            leases: Vec::new(),
        });
    };
    if !settings.enabled {
        return Ok(LeasedRegistry {
            registry,
            bundles: Some(bundle_list),
            leases: Vec::new(),
        });
    }

    let needed = contributing_roots(&registry, command_name, env_override, &bundle_list);
    let published = published_roots(&bundle_list, &needed);
    if published.is_empty() {
        return Ok(LeasedRegistry {
            registry,
            bundles: Some(bundle_list),
            leases: Vec::new(),
        });
    }
    let store = match Store::open(&settings.root) {
        Ok(store) => store,
        Err(error) => {
            if bundle_list.iter().any(|bundle| {
                published.contains(&bundle.root) && bundle.current_cache_version() == BUNDLE_DEV
            }) {
                return Err(crate::error::EnvoyError::EnvironmentBuild(format!(
                    "Could not open development Bundle cache: {error}"
                )));
            }
            tracing::warn!(cache_root = %settings.root.display(), "Bundle caching is unavailable: {error}");
            return Ok(LeasedRegistry {
                registry,
                bundles: Some(bundle_list),
                leases: Vec::new(),
            });
        }
    };

    // A bundle that is already in the store may have no other copy: it is what
    // a stack started from its snapshot runs from while its share is down, and
    // it cannot be fetched again until the share is back. Nothing is cleaned
    // up on such a run, however long ago the rest was last used.
    let from_store = bundle_list
        .iter()
        .any(|bundle| bundle.root.starts_with(store.root()));
    let pruning = settings.clone().with_prune(settings.prune && !from_store);

    let printer = ProgressPrinter::new();
    let (cached, leases) = cache_published(bundle_list.clone(), &published, &store, &printer)?;
    let refreshed_dev = bundle_list
        .iter()
        .zip(&cached)
        .any(|(before, after)| published.contains(&before.root) && after.dev_source().is_some());
    if cached == bundle_list && !refreshed_dev {
        prune_in_background(store, &pruning);
        return Ok(LeasedRegistry {
            registry,
            bundles: Some(bundle_list),
            leases: leases.into_iter().map(|entry| entry.lease).collect(),
        });
    }

    // Aliases and environment files resolve against bundle roots, so the
    // registry is rebuilt from the cached roots rather than patched.
    let mut rebuilt = CommandRegistry::empty();
    rebuilt.load_from_bundles(&cached);
    prune_in_background(store, &pruning);

    if refreshed_dev {
        for name in [Some(command_name), env_override].into_iter().flatten() {
            if registry.get(name).is_some() && rebuilt.get(name).is_none() {
                return Err(crate::error::EnvoyError::EnvironmentBuild(format!(
                    "Command {name:?} is no longer available after refreshing a development Bundle"
                )));
            }
        }
        let updated_needed = contributing_roots(&rebuilt, command_name, env_override, &cached);
        if bundle_list.iter().zip(&cached).any(|(before, after)| {
            !published.contains(&before.root)
                && updated_needed.contains(&after.root)
                && !after.is_metadata_only()
                && (after.dev_source().is_some() || is_published_bundle(&after.root))
        }) {
            return Err(crate::error::EnvoyError::EnvironmentBuild(
                "Development Bundle dependencies changed during caching; retry the command"
                    .to_string(),
            ));
        }
    }
    if rebuilt.get(command_name).is_some() || env_override.is_some() {
        Ok(LeasedRegistry {
            registry: rebuilt,
            bundles: Some(cached),
            leases: leases.into_iter().map(|entry| entry.lease).collect(),
        })
    } else {
        let leases = leases
            .into_iter()
            .filter_map(|entry| {
                let keep = entry.original == entry.cached
                    || match (
                        std::fs::canonicalize(entry.original),
                        std::fs::canonicalize(entry.cached),
                    ) {
                        (Ok(original), Ok(cached)) => original == cached,
                        _ => true,
                    };
                keep.then_some(entry.lease)
            })
            .collect();
        Ok(LeasedRegistry {
            registry,
            bundles: Some(bundle_list),
            leases,
        })
    }
}

/// What the store currently holds, for `--diagnose` and `envoy cache status`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StoreSummary {
    /// Entries a run can use.
    pub entries: usize,
    /// Directories that are not usable entries (incomplete, or from a newer envoy).
    pub unusable: usize,
    /// Total size recorded for the usable entries, in bytes.
    pub bytes: u64,
    /// Bundles the store has found it cannot hold, such as ones whose paths
    /// are too long for the root.
    pub refused: usize,
}

/// Open the store the settings describe if it exists, without creating it.
pub fn existing_store(settings: &CacheSettings) -> Option<Store> {
    match Store::open_existing(&settings.root) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(cache_root = %settings.root.display(), "Cannot inspect Bundle cache: {error}");
            None
        }
    }
}

/// Filesystem types that live on another machine.
#[cfg(any(target_os = "linux", test))]
const NETWORK_FILESYSTEMS: [&str; 11] = [
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "afs",
    "ceph",
    "glusterfs",
    "lustre",
    "9p",
    "davfs",
];

/// Whether `path` lies on a network location.
///
/// A cache there saves little, since every read still crosses the network, and
/// file locks, which keep envoys from filling the same entry at once, are not
/// reliable on some network filesystems.
#[cfg(windows)]
pub fn on_network(path: &Path) -> bool {
    let text = path.to_string_lossy();
    // `\\?\C:\...` is a local path in its long form.
    (text.starts_with(r"\\") && !text.starts_with(r"\\?\")) || text.starts_with(r"\\?\UNC\")
}

/// Whether `path` lies on a network location (see the Windows version).
#[cfg(target_os = "linux")]
pub fn on_network(path: &Path) -> bool {
    std::fs::read_to_string("/proc/self/mounts")
        .is_ok_and(|mounts| is_on_network_mount(path, &mounts))
}

/// Whether `path` lies on a network location (see the Windows version).
///
/// Not detected on this platform.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn on_network(_path: &Path) -> bool {
    false
}

/// Whether the mount holding `path`, as listed in `mounts` (the text of
/// `/proc/self/mounts`), is a network filesystem.
///
/// The longest mount point that is a prefix of `path` is the one that holds it.
#[cfg(any(target_os = "linux", test))]
fn is_on_network_mount(path: &Path, mounts: &str) -> bool {
    let mut holder: Option<(usize, &str)> = None;

    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_device), Some(mount_point), Some(file_system)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };

        // The kernel writes a space in a mount point as \040.
        let mount_point = mount_point.replace("\\040", " ");
        if path.starts_with(&mount_point) {
            let length = mount_point.len();
            if holder.is_none_or(|(longest, _)| length >= longest) {
                holder = Some((length, file_system));
            }
        }
    }

    holder.is_some_and(|(_, file_system)| NETWORK_FILESYSTEMS.contains(&file_system))
}

/// When the store was last pruned in the background, if it ever was.
pub fn last_prune(settings: &CacheSettings) -> Option<SystemTime> {
    std::fs::metadata(settings.root.join(LAST_PRUNE_FILE))
        .and_then(|metadata| metadata.modified())
        .ok()
}

/// Summarize the store, or `None` when it has not been created yet.
///
/// Never creates the store, so looking is free of side effects.
pub fn summarize(settings: &CacheSettings) -> Option<StoreSummary> {
    let store = existing_store(settings)?;
    let mut summary = StoreSummary {
        refused: store.refusals().len(),
        ..StoreSummary::default()
    };
    for entry in store.list() {
        if entry.usable() {
            summary.entries += 1;
            summary.bytes += entry.bytes();
        } else {
            summary.unusable += 1;
        }
    }
    Some(summary)
}

/// Copy the bundles `command_name` needs into the store ahead of time, as
/// `envoy --noop COMMAND` does.
pub fn warm_command(
    registry: &CommandRegistry,
    bundles: &[BundleInfo],
    command_name: &str,
    env_override: Option<&str>,
    store: &Store,
    observer: &dyn Observer,
) -> WarmReport {
    let needed = contributing_roots(registry, command_name, env_override, bundles);
    let wanted: Vec<BundleInfo> = bundles
        .iter()
        .filter(|bundle| needed.contains(&bundle.root))
        .cloned()
        .collect();
    warm(&wanted, store, observer)
}

/// Prune the store without holding up the command, at most once a day.
///
/// It runs on a thread that is simply abandoned if the process ends first:
/// entries are removed by renaming them aside, so being cut short loses
/// nothing, and the next prune finishes the cleanup.
fn prune_in_background(store: Store, settings: &CacheSettings) {
    if !settings.prune {
        return;
    }

    let stamp = settings.root.join(LAST_PRUNE_FILE);
    let recent = std::fs::metadata(&stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < PRUNE_INTERVAL);
    if recent || std::fs::write(&stamp, b"").is_err() {
        return;
    }

    let policy = settings.prune_policy();
    std::thread::spawn(move || {
        let report = store.prune(&policy);
        if !report.removed.is_empty() {
            tracing::debug!(
                removed = report.removed.len(),
                freed_bytes = report.freed_bytes,
                "Pruned the bundle cache"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar};

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn settings(pairs: &[(&str, &str)]) -> CacheSettings {
        CacheSettings::resolve_with(env_of(pairs), None, PathBuf::from("/home/user/.envoy"))
    }

    #[test]
    fn caching_is_on_by_default_under_the_config_root() {
        let defaults = settings(&[]);

        assert!(defaults.enabled);
        assert_eq!(defaults.enabled_by, "the default");
        assert_eq!(
            defaults.root,
            PathBuf::from("/home/user/.envoy").join("cache")
        );
        assert_eq!(defaults.max_idle, Duration::from_secs(30 * 24 * 60 * 60));
        assert_eq!(defaults.max_bytes, None);
    }

    #[test]
    fn retention_settings_are_read_and_bad_values_fall_back() {
        let tuned = settings(&[
            ("ENVOY_CACHE_MAX_IDLE_DAYS", "7"),
            ("ENVOY_CACHE_MAX_SIZE", "500GB"),
        ]);
        assert_eq!(tuned.max_idle, Duration::from_secs(7 * 24 * 60 * 60));
        assert_eq!(tuned.max_bytes, Some(500 * (1 << 30)));

        let bad = settings(&[
            ("ENVOY_CACHE_MAX_IDLE_DAYS", "soon"),
            ("ENVOY_CACHE_MAX_SIZE", "lots"),
        ]);
        assert_eq!(bad.max_idle, Duration::from_secs(30 * 24 * 60 * 60));
        assert_eq!(bad.max_bytes, None);
    }

    #[test]
    fn sizes_parse() {
        for (text, bytes) in [
            ("1024", 1024),
            ("2KB", 2048),
            ("20 mb", 20 << 20),
            ("1T", 1 << 40),
        ] {
            assert_eq!(parse_size(text), Some(bytes), "{text}");
        }
        for text in ["", "GB", "12 parsecs", "-5"] {
            assert_eq!(parse_size(text), None, "{text}");
        }
    }

    /// The shim cannot depend on this crate, so it finds the config root with
    /// the store's copy of this rule. The two must never drift apart.
    #[test]
    fn the_app_and_the_shim_agree_on_the_config_root() {
        let _lock = crate::env_test_lock::MUTEX
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        assert_eq!(
            config_root(),
            envoy_store::settings::config_root(&|name| std::env::var_os(name))
        );
    }

    #[test]
    fn the_switches_and_the_root_reach_the_settings_unchanged() {
        let off = settings(&[("ENVOY_CACHE", "off"), ("ENVOY_CACHE_ROOT", "/elsewhere")]);

        assert!(!off.enabled);
        assert_eq!(off.enabled_by, "ENVOY_CACHE");
        assert_eq!(off.root, PathBuf::from("/elsewhere"));
    }

    fn published(root: &Path, namespace: &str, name: &str, version: &str) -> BundleInfo {
        let dir = root.join(name).join(version);
        fs::create_dir_all(dir.join(".envoy")).expect(".envoy is created");
        fs::write(
            dir.join(".bundle"),
            json!({"bndlid": format!("{namespace}:{name}"), "name": name, "version": version})
                .to_string(),
        )
        .expect("marker is written");
        BundleInfo::new(dir, name.to_string(), namespace.to_string())
    }

    fn write_env(bundle: &BundleInfo, file_name: &str, contents: &str) -> BundleInfo {
        fs::write(bundle.root.join(".envoy").join(file_name), contents).expect("env file");
        BundleInfo::new(
            bundle.root.clone(),
            bundle.name.clone(),
            bundle.namespace.clone(),
        )
    }

    /// `tool` defines the `run` command, `globals` has a global_env.json, `lib`
    /// supplies the tool_env.json that `run` loads, and `other` does nothing for it.
    fn studio(root: &Path) -> Vec<BundleInfo> {
        let tool = published(root, "gt", "tool", "1.0.0");
        let tool = write_env(
            &tool,
            "commands.json",
            r#"{"run": {"environment": ["tool_env.json"], "alias": ["tool"]}}"#,
        );
        let globals = write_env(
            &published(root, "gt", "globals", "1.0.0"),
            "global_env.json",
            "{}",
        );
        let lib = write_env(
            &published(root, "ext", "lib", "2.0.0"),
            "tool_env.json",
            "{}",
        );
        let other = write_env(
            &published(root, "ext", "other", "3.0.0"),
            "other_env.json",
            "{}",
        );
        vec![tool, globals, lib, other]
    }

    #[test]
    fn only_bundles_that_contribute_to_the_command_are_needed() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);

        let needed = contributing_roots(&registry, "run", None, &bundles);

        let expected: HashSet<PathBuf> = bundles[..3].iter().map(|b| b.root.clone()).collect();
        assert_eq!(needed, expected, "tool, globals and lib, but not other");
    }

    #[test]
    fn compiled_static_environment_does_not_require_its_owner_in_the_cache() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        bundles[1].set_compiled_env(HashMap::from([(
            "global_env.json".to_string(),
            r#"{"PROJECT":"studio"}"#.to_string(),
        )]));
        bundles[2].set_compiled_env(HashMap::from([(
            "tool_env.json".to_string(),
            r#"{"LIBRARY":"${__BUNDLE__}/lib"}"#.to_string(),
        )]));
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);

        let needed = contributing_roots(&registry, "run", None, &bundles);

        assert!(needed.contains(&bundles[0].root), "command owner");
        assert!(!needed.contains(&bundles[1].root), "compiled static global");
        assert!(
            needed.contains(&bundles[2].root),
            "bundle path is referenced"
        );
        assert!(!needed.contains(&bundles[3].root), "unrelated bundle");
    }

    #[test]
    fn compiled_file_scoped_variables_keep_their_bundle_in_the_cache() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        for token in [
            "__BUNDLE__",
            "__BUNDLE_ENV__",
            "__BUNDLE_NAME__",
            "__FILE__",
        ] {
            bundles[1].set_compiled_env(HashMap::from([(
                "global_env.json".to_string(),
                format!(r#"{{"PATH_VALUE":"${{{token}}}"}}"#),
            )]));
            let needed = contributing_roots(&registry, "run", None, &bundles);
            assert!(needed.contains(&bundles[1].root), "{token}");
        }
    }

    #[test]
    fn compiled_unicode_escaped_placeholders_keep_their_bundle_in_the_cache() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        for contents in [
            r#"{"PATH_VALUE":"${\u005f\u005fBUNDLE\u005f\u005f}/lib"}"#,
            r#"{"PATH_VALUE":"${__BUNDLE\u005fENV__}/lib"}"#,
            r#"{"PATH_VALUE":"${__BUNDLE\u005fNAME__}"}"#,
            r#"{"PATH_VALUE":"${\u005f_FILE__}"}"#,
            r#"[["PATH_VALUE", "static"], ["PATH_VALUE", "${\u005f\u005fBUNDLE__}"]]"#,
        ] {
            bundles[1].set_compiled_env(HashMap::from([(
                "global_env.json".to_string(),
                contents.to_string(),
            )]));
            let needed = contributing_roots(&registry, "run", None, &bundles);
            assert!(needed.contains(&bundles[1].root), "{contents}");
        }
    }

    #[test]
    fn compiled_commands_remain_available_when_the_source_file_is_missing() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        let path = bundles[0].envoy_env().join("commands.json");
        let commands = fs::read_to_string(&path).expect("command definitions");
        bundles[0].set_compiled_env(HashMap::from([("commands.json".to_string(), commands)]));
        fs::remove_file(path).expect("remove original commands");

        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        assert!(registry.get("run").is_some());
    }

    #[test]
    fn compiled_environment_survives_cache_root_substitution() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        let global = r#"{"PROJECT":"studio"}"#;
        let lib = r#"{"LIBRARY":"${__BUNDLE__}/lib"}"#;
        fs::write(bundles[1].envoy_env().join("global_env.json"), global)
            .expect("global environment");
        fs::write(bundles[2].envoy_env().join("tool_env.json"), lib).expect("tool environment");
        bundles[1].set_compiled_env(HashMap::from([(
            "global_env.json".to_string(),
            global.to_string(),
        )]));
        bundles[2].set_compiled_env(HashMap::from([(
            "tool_env.json".to_string(),
            lib.to_string(),
        )]));
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };
        let (registry, cached) =
            cache_for_command(registry, Some(bundles.clone()), "run", None, &settings).unwrap();
        let cached = cached.expect("bundles");
        assert_eq!(cached[1].root, bundles[1].root);
        assert!(cached[2].root.starts_with(&settings.root));
        fs::remove_file(bundles[1].envoy_env().join("global_env.json"))
            .expect("remove original compiled file");
        let (env, _) =
            crate::runtime::prepare_env("run", &registry, Some(&cached), false, None, None)
                .expect("environment uses compiled contents");
        assert_eq!(env.get("PROJECT").map(String::as_str), Some("studio"));
        assert_eq!(
            env.get("LIBRARY").map(PathBuf::from),
            Some(cached[2].root.join("lib"))
        );
    }

    #[test]
    fn matching_compiled_stack_avoids_caching_static_environment_bundles() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let stack_path = temp.path().join("studio.estack");
        let entries = bundles
            .iter()
            .map(|bundle| {
                format!(
                    "  - path: '{}'\n",
                    bundle.root.display().to_string().replace('\'', "''")
                )
            })
            .collect::<String>();
        let source = format!("namespace: gt\nbundles:\n{entries}");
        fs::write(&stack_path, &source).expect("stack");
        let compiled = crate::compiled_stack::compile(&stack_path).expect("compile stack");
        fs::write(stack_path.with_extension("estackc"), compiled).expect("sidecar");
        let stack = crate::stack::Stack::new(&stack_path).expect("stack loads");
        let infos = stack.bundle_infos().expect("bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let needed = contributing_roots(&registry, "run", None, &infos);
        assert!(needed.contains(&infos[0].root), "command owner");
        assert!(!needed.contains(&infos[1].root), "compiled static global");
        assert!(
            !needed.contains(&infos[2].root),
            "compiled static command environment"
        );

        let checkout = temp.path().join("checkout");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout");
        let (overridden, problems) =
            crate::runtime::apply_bundle_overrides(infos, &[("gt:tool".to_string(), checkout)]);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            overridden
                .iter()
                .all(|bundle| bundle.compiled_env().is_empty()),
            "an override returns the entire Stack to live metadata"
        );

        fs::write(&stack_path, format!("{source}# changed\n")).expect("change stack");
        let stale = crate::stack::Stack::new(&stack_path).expect("changed stack loads");
        let infos = stale.bundle_infos().expect("live bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let needed = contributing_roots(&registry, "run", None, &infos);
        assert!(needed.contains(&infos[1].root), "stale sidecar falls back");
        assert!(needed.contains(&infos[2].root), "stale sidecar falls back");
    }

    #[test]
    fn compiled_static_environment_is_available_from_snapshot_offline() {
        let temp = tempdir().expect("tempdir is created");
        let share = temp.path().join("share");
        fs::create_dir(&share).expect("share");
        let bundles = studio(&share);
        fs::write(
            bundles[1].envoy_env().join("global_env.json"),
            r#"{"PROJECT":"studio"}"#,
        )
        .expect("global environment");
        let stack_path = share.join("studio.estack");
        let entries = bundles
            .iter()
            .map(|bundle| {
                format!(
                    "  - path: '{}'\n",
                    bundle.root.display().to_string().replace('\'', "''")
                )
            })
            .collect::<String>();
        fs::write(&stack_path, format!("namespace: gt\nbundles:\n{entries}")).expect("stack");
        let compiled = crate::compiled_stack::compile(&stack_path).expect("compile");
        fs::write(stack_path.with_extension("estackc"), compiled).expect("sidecar");
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };
        let selector = stack_path.to_string_lossy().to_string();
        let stack =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("stack");
        let infos = stack.bundle_infos().expect("bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        stack.save_snapshot(&settings.root).expect("snapshot");
        let (_, cached) = cache_for_command(registry, Some(infos), "run", None, &settings).unwrap();
        let cached = cached.expect("cached bundles");
        assert!(cached[0].root.starts_with(&settings.root), "command cached");
        assert_eq!(
            fs::canonicalize(&cached[1].root).unwrap(),
            fs::canonicalize(&bundles[1].root).unwrap(),
            "static global not cached"
        );
        assert_eq!(
            fs::canonicalize(&cached[2].root).unwrap(),
            fs::canonicalize(&bundles[2].root).unwrap(),
            "static command env not cached"
        );

        fs::rename(&share, temp.path().join("offline")).expect("simulate unavailable share");
        let offline =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("snapshot");
        let infos = offline.bundle_infos().expect("offline bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let (env, _) =
            crate::runtime::prepare_env("run", &registry, Some(&infos), false, None, None)
                .expect("compiled global survives offline");
        assert_eq!(env.get("PROJECT").map(String::as_str), Some("studio"));
    }

    #[test]
    fn compiled_escaped_bundle_path_is_cached_and_available_offline() {
        let temp = tempdir().expect("tempdir is created");
        let share = temp.path().join("share");
        fs::create_dir(&share).expect("share");
        let bundles = studio(&share);
        fs::write(
            bundles[1].envoy_env().join("global_env.json"),
            r#"{"PROJECT_ROOT":"${\u005f\u005fBUNDLE\u005f\u005f}/lib"}"#,
        )
        .expect("global environment");
        let stack_path = share.join("studio.estack");
        let entries = bundles
            .iter()
            .map(|bundle| {
                format!(
                    "  - path: '{}'\n",
                    bundle.root.display().to_string().replace('\'', "''")
                )
            })
            .collect::<String>();
        fs::write(&stack_path, format!("namespace: gt\nbundles:\n{entries}")).expect("stack");
        let compiled = crate::compiled_stack::compile(&stack_path).expect("compile");
        fs::write(stack_path.with_extension("estackc"), compiled).expect("sidecar");
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };
        let selector = stack_path.to_string_lossy().to_string();
        let stack =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("stack");
        let infos = stack.bundle_infos().expect("bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        stack.save_snapshot(&settings.root).expect("snapshot");
        let (_, cached) = cache_for_command(registry, Some(infos), "run", None, &settings).unwrap();
        let cached = cached.expect("cached bundles");
        assert!(cached[1].root.starts_with(&settings.root));

        fs::rename(&share, temp.path().join("offline")).expect("simulate unavailable share");
        let offline =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("snapshot");
        let infos = offline.bundle_infos().expect("offline bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let (env, _) =
            crate::runtime::prepare_env("run", &registry, Some(&infos), false, None, None)
                .expect("escaped bundle path resolves offline");
        assert_eq!(
            env.get("PROJECT_ROOT").map(PathBuf::from),
            Some(cached[1].root.join("lib"))
        );
    }

    #[test]
    fn offline_nested_checkout_uses_its_own_environment() {
        let temp = tempdir().expect("tempdir is created");
        let stack_share = temp.path().join("stack-share");
        fs::create_dir(&stack_share).expect("stack share");
        let parent = temp.path().join("published").join("1.0.0");
        let checkout = parent.join("checkout");
        fs::create_dir_all(parent.join(".envoy")).expect("parent environment");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout environment");
        fs::write(
            parent.join(".bundle"),
            r#"{"bndlid":"gt:parent","version":"1.0.0"}"#,
        )
        .expect("parent marker");
        fs::write(
            parent.join(".envoy").join("global_env.json"),
            r#"{"PARENT":"compiled"}"#,
        )
        .expect("parent environment");
        fs::write(
            checkout.join(".envoy").join("commands.json"),
            r#"{"run":{"environment":["local_env.json"],"alias":["run"]}}"#,
        )
        .expect("checkout command");
        fs::write(
            checkout.join(".envoy").join("global_env.json"),
            r#"{"LOCAL_GLOBAL":"live"}"#,
        )
        .expect("checkout global");
        fs::write(
            checkout.join(".envoy").join("local_env.json"),
            r#"{"LOCAL_COMMAND":"live"}"#,
        )
        .expect("checkout command environment");
        let stack_path = stack_share.join("studio.estack");
        let entries = [&parent, &checkout]
            .iter()
            .map(|path| {
                format!(
                    "  - path: '{}'\n",
                    path.display().to_string().replace('\'', "''")
                )
            })
            .collect::<String>();
        fs::write(&stack_path, format!("namespace: gt\nbundles:\n{entries}")).expect("stack");
        let compiled = crate::compiled_stack::compile(&stack_path).expect("compile");
        fs::write(stack_path.with_extension("estackc"), compiled).expect("sidecar");
        let cache = temp.path().join("store");
        let selector = stack_path.to_string_lossy().to_string();
        let stack = crate::stack::Stack::from_selector(&selector, Some(&cache)).expect("stack");
        stack.save_snapshot(&cache).expect("snapshot");
        fs::rename(&stack_share, temp.path().join("offline")).expect("disconnect stack share");

        let offline =
            crate::stack::Stack::from_selector(&selector, Some(&cache)).expect("snapshot");
        let infos = offline.bundle_infos().expect("offline bundle infos");
        assert!(infos[0].is_metadata_only());
        assert!(!infos[1].is_metadata_only());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let (env, _) =
            crate::runtime::prepare_env("run", &registry, Some(&infos), false, None, None)
                .expect("available nested checkout environment");
        assert_eq!(env.get("PARENT").map(String::as_str), Some("compiled"));
        assert_eq!(env.get("LOCAL_GLOBAL").map(String::as_str), Some("live"));
        assert_eq!(env.get("LOCAL_COMMAND").map(String::as_str), Some("live"));
    }

    #[test]
    fn offline_nested_metadata_only_bundle_still_requires_its_files() {
        let temp = tempdir().expect("tempdir is created");
        let root = temp.path().join("checkout");
        fs::create_dir_all(root.join(".envoy")).expect("checkout environment");
        fs::write(
            root.join(".envoy").join("commands.json"),
            r#"{"run":{"environment":[],"alias":["run"]}}"#,
        )
        .expect("checkout command");
        let parent = BundleInfo::new(root.clone(), "checkout".into(), "gt".into());
        let child = BundleInfo::from_compiled_snapshot(
            root.join("nested"),
            "published".into(),
            "gt".into(),
            "1.0.0".into(),
            HashMap::from([(
                "global_env.json".into(),
                r#"{"PATH_VALUE":"${__BUNDLE__}/lib"}"#.into(),
            )]),
            vec!["global_env.json".into()],
        );
        let bundles = vec![parent, child];
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let error =
            crate::runtime::prepare_env("run", &registry, Some(&bundles), false, None, None)
                .expect_err("the nested published Bundle is unavailable");
        assert!(error.to_string().contains("gt:published"), "{error}");
    }

    #[test]
    fn offline_mutable_command_does_not_skip_missing_published_environment() {
        let temp = tempdir().expect("tempdir is created");
        let share = temp.path().join("share");
        fs::create_dir(&share).expect("share");
        let bundles = studio(&share);
        fs::write(
            bundles[2].envoy_env().join("extra_env.json"),
            r#"{"EXTRA":"required"}"#,
        )
        .expect("extra published environment");
        let checkout = temp.path().join("checkout");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout");
        fs::write(
            checkout.join(".envoy").join("commands.json"),
            r#"{"later":{"environment":["extra_env.json"],"alias":["later"]}}"#,
        )
        .expect("mutable command");
        let stack_path = share.join("studio.estack");
        let mut paths: Vec<_> = bundles.iter().map(|bundle| bundle.root.clone()).collect();
        paths.push(checkout);
        let entries = paths
            .iter()
            .map(|path| {
                format!(
                    "  - path: '{}'\n",
                    path.display().to_string().replace('\'', "''")
                )
            })
            .collect::<String>();
        fs::write(&stack_path, format!("namespace: gt\nbundles:\n{entries}")).expect("stack");
        let compiled = crate::compiled_stack::compile(&stack_path).expect("compile");
        fs::write(stack_path.with_extension("estackc"), compiled).expect("sidecar");
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };
        let selector = stack_path.to_string_lossy().to_string();
        let stack =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("stack");
        let infos = stack.bundle_infos().expect("bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        stack.save_snapshot(&settings.root).expect("snapshot");
        let (_, cached) = cache_for_command(registry, Some(infos), "run", None, &settings).unwrap();
        let cached = cached.expect("cached bundles");
        assert_eq!(
            fs::canonicalize(&cached[2].root).unwrap(),
            fs::canonicalize(&bundles[2].root).unwrap(),
            "extra env owner not cached"
        );
        fs::rename(&share, temp.path().join("offline")).expect("simulate unavailable share");

        let offline =
            crate::stack::Stack::from_selector(&selector, Some(&settings.root)).expect("snapshot");
        let infos = offline.bundle_infos().expect("offline bundle infos");
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        let store = Store::open_existing(&settings.root)
            .expect("store opens")
            .expect("store exists");
        let report = warm_command(
            &registry,
            &infos,
            "later",
            None,
            &store,
            &envoy_store::Quiet,
        );
        assert!(
            report
                .failed
                .iter()
                .any(|(label, _)| label == "ext:lib@2.0.0"),
            "{report:?}"
        );
        let error =
            crate::runtime::prepare_env("later", &registry, Some(&infos), false, None, None)
                .expect_err("missing published environment must not be skipped");
        assert!(error.to_string().contains("unavailable"), "{error}");
    }

    #[test]
    fn metadata_only_command_owner_cannot_run_without_its_bundle() {
        let temp = tempdir().expect("tempdir is created");
        let contents = HashMap::from([(
            "commands.json".to_string(),
            r#"{"missing":{"environment":[],"alias":["missing"]}}"#.to_string(),
        )]);
        let bundle = BundleInfo::from_compiled_snapshot(
            temp.path().join("unavailable"),
            "tool".to_string(),
            "gt".to_string(),
            "1.0.0".to_string(),
            contents,
            vec!["commands.json".to_string()],
        );
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(std::slice::from_ref(&bundle));
        let error = crate::runtime::prepare_env(
            "missing",
            &registry,
            Some(std::slice::from_ref(&bundle)),
            false,
            None,
            None,
        )
        .expect_err("metadata alone must not make an unavailable command runnable");
        assert!(error.to_string().contains("unavailable"), "{error}");

        let (_, problems) = crate::runtime::apply_bundle_overrides(
            vec![bundle],
            &[("gt:tool".to_string(), temp.path().join("checkout"))],
        );
        assert!(matches!(
            problems.as_slice(),
            [crate::runtime::BundleOverrideProblem::OfflineCompiled { .. }]
        ));
    }

    #[test]
    fn needed_published_bundles_run_from_the_store_and_the_rest_stay_put() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };

        let (registry, cached) =
            cache_for_command(registry, Some(bundles.clone()), "run", None, &settings).unwrap();

        let cached = cached.expect("bundles are returned");
        for (original, now) in bundles[..3].iter().zip(&cached[..3]) {
            assert!(
                now.root.starts_with(&settings.root),
                "{} is cached",
                now.bndlid()
            );
            assert_eq!(now.bndlid(), original.bndlid());
        }
        assert_eq!(
            cached[3].root, bundles[3].root,
            "an unneeded bundle is left alone"
        );
        let defined_in = registry.get("run").and_then(|c| c.envoy_env_dir.clone());
        assert!(defined_in.is_some_and(|dir| dir.starts_with(&settings.root)));
    }

    #[test]
    fn nothing_is_copied_when_caching_is_off() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let off = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[("ENVOY_CACHE", "off")])
        };

        let (_, cached) =
            cache_for_command(registry, Some(bundles.clone()), "run", None, &off).unwrap();

        assert_eq!(cached, Some(bundles));
        assert!(
            !off.root.exists(),
            "an off switch must not even create the store"
        );
    }

    #[test]
    fn a_run_whose_bundles_already_come_from_the_store_never_cleans_it_up() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };

        // From their source, the store is looked after as ever.
        let (registry, cached) =
            cache_for_command(registry, Some(bundles), "run", None, &settings).unwrap();
        assert!(
            last_prune(&settings).is_some(),
            "a run from the source cleans up at most once a day"
        );
        fs::remove_file(settings.root.join(LAST_PRUNE_FILE)).expect("the stamp is removed");

        // From the store itself, as when a stack starts without its share, the
        // copies there may be the only ones, so nothing is removed.
        let cached = cached.expect("bundles are returned");
        let (_, again) =
            cache_for_command(registry, Some(cached.clone()), "run", None, &settings).unwrap();

        assert_eq!(again, Some(cached));
        assert!(
            last_prune(&settings).is_none(),
            "no cleanup is started while the only copies are local"
        );
    }

    #[test]
    fn a_run_that_needs_only_checkouts_never_creates_the_store() {
        let temp = tempdir().expect("tempdir is created");
        let checkout = temp.path().join("gt").join("dev");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout is created");
        fs::write(
            checkout.join(".envoy").join("commands.json"),
            r#"{"dev": {"environment": []}}"#,
        )
        .expect("commands are written");
        let bundles = vec![BundleInfo::new(
            checkout,
            "dev".to_string(),
            "gt".to_string(),
        )];
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let on = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };

        let (_, unchanged) =
            cache_for_command(registry, Some(bundles.clone()), "dev", None, &on).unwrap();

        assert_eq!(unchanged, Some(bundles));
        assert!(
            !on.root.exists(),
            "there is nothing to cache, so the store is not created"
        );
    }

    #[test]
    fn a_bundle_without_a_usable_version_stays_on_the_share() {
        let temp = tempdir().expect("tempdir is created");
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let unsafe_version = published(temp.path(), "gt", "odd", "9.9.9");
        fs::write(
            unsafe_version.root.join(".bundle"),
            json!({"bndlid": "gt:odd", "version": "../escape"}).to_string(),
        )
        .expect("marker is rewritten");
        let needed = HashSet::from([unsafe_version.root.clone()]);

        let cached = cache_bundles(
            vec![unsafe_version.clone()],
            &needed,
            &store,
            &envoy_store::Quiet,
        )
        .unwrap();

        assert_eq!(cached, vec![unsafe_version]);
        assert!(store.list().is_empty());
    }

    #[test]
    fn checkouts_are_never_cached() {
        let temp = tempdir().expect("tempdir is created");
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let checkout = temp.path().join("gt").join("dev");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout is created");
        let info = BundleInfo::new(checkout.clone(), "dev".to_string(), "gt".to_string());
        let needed = HashSet::from([checkout]);

        let cached =
            cache_bundles(vec![info.clone()], &needed, &store, &envoy_store::Quiet).unwrap();

        assert_eq!(cached, vec![info]);
        assert!(store.list().is_empty());
    }

    #[test]
    fn a_mount_is_judged_by_the_longest_mount_point_that_holds_the_path() {
        let mounts = "\
rootfs / ext4 rw 0 0
server:/export /home nfs4 rw 0 0
/dev/sdb1 /home/me/local ext4 rw 0 0
//nas/share /mnt/with\\040space cifs rw 0 0
";

        assert!(is_on_network_mount(
            Path::new("/home/someone/.envoy/cache"),
            mounts
        ));
        assert!(
            !is_on_network_mount(Path::new("/home/me/local/.envoy/cache"), mounts),
            "a local disk mounted inside a network home is local"
        );
        assert!(!is_on_network_mount(Path::new("/var/cache/envoy"), mounts));
        assert!(is_on_network_mount(
            Path::new("/mnt/with space/cache"),
            mounts
        ));
        assert!(!is_on_network_mount(Path::new("relative/cache"), mounts));
    }

    #[cfg(windows)]
    #[test]
    fn a_unc_path_is_on_the_network_and_a_long_local_path_is_not() {
        assert!(on_network(Path::new(r"\\server\share\cache")));
        assert!(on_network(Path::new(r"\\?\UNC\server\share\cache")));
        assert!(!on_network(Path::new(r"\\?\C:\Users\me\.envoy\cache")));
        assert!(!on_network(Path::new(r"C:\Users\me\.envoy\cache")));
    }

    #[test]
    fn warm_copies_every_published_bundle_and_explains_the_rest() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        let checkout = temp.path().join("gt").join("dev");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout is created");
        bundles.push(BundleInfo::new(
            checkout,
            "dev".to_string(),
            "gt".to_string(),
        ));
        let store = Store::open(temp.path().join("store")).expect("store opens");

        let first = warm(&bundles, &store, &envoy_store::Quiet);

        assert_eq!(first.filled.len(), 4);
        assert!(first.filled.contains(&"gt:tool@1.0.0".to_string()));
        assert_eq!(first.already_cached, 0);
        assert!(first.failed.is_empty());
        assert_eq!(first.not_cacheable.len(), 1);
        assert_eq!(first.not_cacheable[0].0, "gt:dev");
        assert!(first.not_cacheable[0].1.contains(".bundle marker"));

        let second = warm(&bundles, &store, &envoy_store::Quiet);
        assert!(second.filled.is_empty(), "everything is already local");
        assert_eq!(second.already_cached, 4);
    }

    #[test]
    fn mutable_dev_bundle_refreshes_cached_metadata_after_republication() {
        let temp = tempdir().expect("tempdir is created");
        let dev = published(temp.path(), "gt", "tool", "dev");
        let commands = r#"{"run":{"environment":[],"alias":["tool"]}}"#;
        fs::write(dev.envoy_env().join("commands.json"), commands).unwrap();
        fs::write(
            dev.envoy_env().join("global_env.json"),
            r#"{"PROJECT":"old"}"#,
        )
        .unwrap();
        let cache = temp.path().join("store");
        let store = Store::open(&cache).unwrap();
        let key = EntryKey::new("gt", "tool", "dev").unwrap();
        fs::write(
            dev.root.join(".bundle"),
            r#"{"bndlid":"gt:tool","version":"dev","published":"first"}"#,
        )
        .unwrap();
        drop(store.ensure(&key, &dev.root, &envoy_store::Quiet).unwrap());
        fs::write(
            dev.root.join(".bundle"),
            r#"{"bndlid":"gt:tool","version":"dev","published":"second"}"#,
        )
        .unwrap();
        fs::write(
            dev.envoy_env().join("global_env.json"),
            r#"{"PROJECT":"new"}"#,
        )
        .unwrap();

        let info = BundleInfo::new(dev.root.clone(), "tool".into(), "gt".into());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(std::slice::from_ref(&info));
        let settings = CacheSettings {
            root: cache,
            ..settings(&[])
        };
        let (registry, bundles) =
            cache_for_command(registry, Some(vec![info.clone()]), "run", None, &settings).unwrap();
        let bundles = bundles.unwrap();
        assert!(bundles[0].root.starts_with(store.root()));
        let (env, _) =
            crate::runtime::prepare_env("run", &registry, Some(&bundles), false, None, None)
                .expect("refreshed dev environment");
        assert_eq!(env.get("PROJECT").map(String::as_str), Some("new"));
        let report = warm(std::slice::from_ref(&info), &store, &envoy_store::Quiet);
        assert_eq!(report.already_cached, 1);
        assert!(report.failed.is_empty());
        assert!(matches!(standing(&info, Some(&store)), Standing::Cached));
    }

    #[test]
    fn warm_reports_an_uncacheable_development_bundle_as_a_failure() {
        let temp = tempdir().unwrap();
        let dev = published(temp.path(), "gt", "tool", "dev");
        let info = BundleInfo::new(dev.root, "tool".into(), "invalid namespace".into());
        let store = Store::open(temp.path().join("store")).unwrap();

        let report = warm(&[info], &store, &envoy_store::Quiet);

        assert_eq!(report.failed.len(), 1);
        assert!(report.not_cacheable.is_empty());
    }

    #[test]
    fn newly_development_bundle_fails_when_the_store_cannot_open() {
        let temp = tempdir().unwrap();
        let bundle = published(temp.path(), "gt", "tool", "1.0");
        fs::write(
            bundle.envoy_env().join("commands.json"),
            r#"{"run":{"environment":[],"alias":["tool"]}}"#,
        )
        .unwrap();
        let bundle = BundleInfo::new(bundle.root, "tool".into(), "gt".into());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(std::slice::from_ref(&bundle));
        fs::write(
            bundle.root.join(".bundle"),
            r#"{"bndlid":"gt:tool","version":"dev"}"#,
        )
        .unwrap();
        let invalid_root = temp.path().join("not-a-directory");
        fs::write(&invalid_root, "file").unwrap();
        let settings = CacheSettings {
            root: invalid_root,
            ..settings(&[])
        };
        assert!(cache_for_command(registry, Some(vec![bundle]), "run", None, &settings).is_err());
    }

    #[test]
    fn newly_development_bundle_propagates_a_cache_refusal() {
        let temp = tempdir().unwrap();
        let bundle = published(temp.path(), "gt", "tool", "1.0");
        fs::write(
            bundle.root.join(".bundle"),
            r#"{"bndlid":"gt:tool","version":"dev"}"#,
        )
        .unwrap();
        let store = Store::open(temp.path().join("store"))
            .unwrap()
            .with_path_cap(PathCap::Limit(1));
        let needed = HashSet::from([bundle.root.clone()]);
        assert!(cache_bundles(vec![bundle], &needed, &store, &envoy_store::Quiet).is_err());
    }

    #[test]
    fn development_override_uses_the_physical_source_identity() {
        let temp = tempdir().unwrap();
        let source = published(temp.path(), "gt", "actual", "dev");
        let target = published(temp.path(), "studio", "tool", "1.0");
        let (overrides, problems) = crate::runtime::apply_bundle_overrides(
            vec![target],
            &[("studio:tool".into(), source.root.clone())],
        );
        assert!(problems.is_empty());
        let store = Store::open(temp.path().join("store")).unwrap();
        let needed = HashSet::from([source.root.clone()]);
        let bundles = cache_bundles(overrides, &needed, &store, &envoy_store::Quiet).unwrap();
        assert!(bundles[0].root.starts_with(store.root()));
        assert_eq!(bundles[0].bndlid(), "studio:tool");

        let namespaced = Bundle::new(&source.root, Some("studio"))
            .unwrap()
            .refreshed_info();
        let needed = HashSet::from([namespaced.root.clone()]);
        let bundles =
            cache_bundles(vec![namespaced], &needed, &store, &envoy_store::Quiet).unwrap();
        assert_eq!(bundles[0].bndlid(), "studio:actual");
        assert!(bundles[0].root.starts_with(store.root()));
    }

    #[test]
    fn development_source_identity_must_match_its_discovered_identity() {
        let temp = tempdir().unwrap();
        let source = published(temp.path(), "gt", "tool", "dev");
        fs::write(
            source.root.join(".bundle"),
            r#"{"bndlid":"gt:other","version":"dev"}"#,
        )
        .unwrap();
        let store = Store::open(temp.path().join("store")).unwrap();
        let needed = HashSet::from([source.root.clone()]);
        let error = cache_bundles(vec![source], &needed, &store, &envoy_store::Quiet)
            .expect_err("changed physical identity must be rejected");
        assert!(error.to_string().contains("identity or version changed"));
    }

    #[test]
    fn refreshing_a_cached_development_root_rebuilds_or_rejects_its_command() {
        for remove in [false, true] {
            let temp = tempdir().unwrap();
            let source = published(temp.path(), "gt", "tool", "dev");
            let commands = source.envoy_env().join("commands.json");
            fs::write(&commands, r#"{"run":{"environment":[],"alias":["old"]}}"#).unwrap();
            let source = BundleInfo::new(source.root, "tool".into(), "gt".into());
            let mut registry = CommandRegistry::empty();
            registry.load_from_bundles(std::slice::from_ref(&source));
            let settings = CacheSettings {
                root: temp.path().join("store"),
                prune: false,
                ..settings(&[])
            };
            let first =
                cache_for_command_leased(registry, Some(vec![source]), "run", None, &settings)
                    .unwrap();
            let registry = first.registry.clone();
            let bundles = first.bundles.clone();
            drop(first);
            fs::write(
                commands,
                if remove {
                    "{}"
                } else {
                    r#"{"run":{"environment":[],"alias":["new"]}}"#
                },
            )
            .unwrap();

            let refreshed = cache_for_command_leased(registry, bundles, "run", None, &settings);
            if remove {
                assert!(
                    refreshed.is_err(),
                    "removed commands must not use a stale definition"
                );
            } else {
                let refreshed = refreshed.unwrap();
                assert_eq!(
                    refreshed.registry.get("run").unwrap().alias,
                    Some(vec!["new".into()])
                );
            }
        }
    }

    #[test]
    fn development_dependency_changes_require_a_new_selection() {
        let temp = tempdir().unwrap();
        let first = published(temp.path(), "gt", "tool", "dev");
        let commands = first.envoy_env().join("commands.json");
        fs::write(&commands, r#"{"run":{"environment":[],"alias":["tool"]}}"#).unwrap();
        let first = BundleInfo::new(first.root, "tool".into(), "gt".into());
        let other = write_env(
            &published(temp.path(), "gt", "other", "dev"),
            "extra_env.json",
            r#"{"EXTRA":"yes"}"#,
        );
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&[first.clone(), other.clone()]);
        let settings = CacheSettings {
            root: temp.path().join("store"),
            prune: false,
            ..settings(&[])
        };
        let initial =
            cache_for_command_leased(registry, Some(vec![first, other]), "run", None, &settings)
                .unwrap();
        let registry = initial.registry.clone();
        let bundles = initial.bundles.clone();
        drop(initial);
        fs::write(
            commands,
            r#"{"run":{"environment":["extra_env.json"],"alias":["tool"]}}"#,
        )
        .unwrap();

        let result = cache_for_command_leased(registry, bundles, "run", None, &settings);
        let error = match result {
            Ok(_) => panic!("a new dependency must trigger a retry"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("dependencies changed"));
    }

    #[test]
    fn standalone_registry_fallback_keeps_leases_for_original_cached_roots() {
        let temp = tempdir().unwrap();
        let first = write_env(
            &published(temp.path(), "gt", "first", "1.0"),
            "global_env.json",
            "{}",
        );
        let second = write_env(
            &published(temp.path(), "gt", "second", "1.0"),
            "global_env.json",
            "{}",
        );
        let store = Store::open(temp.path().join("store")).unwrap();
        let key = EntryKey::new("gt", "first", "1.0").unwrap();
        let entry = store
            .ensure(&key, &first.root, &envoy_store::Quiet)
            .unwrap();
        let cached = first.at_root(entry.path.clone());
        drop(entry);
        let command_file = temp.path().join("commands.json");
        fs::write(
            &command_file,
            r#"{"run":{"environment":[],"alias":["tool"]}}"#,
        )
        .unwrap();
        let mut registry = CommandRegistry::new(Some(&command_file)).unwrap();
        registry.load_from_bundles(&[cached.clone(), second.clone()]);
        let settings = CacheSettings {
            root: store.root().to_path_buf(),
            prune: false,
            ..settings(&[])
        };
        let leased =
            cache_for_command_leased(registry, Some(vec![cached, second]), "run", None, &settings)
                .unwrap();
        assert!(leased.registry.get("run").is_some());

        assert!(store.clear().in_use.contains(&key));
        drop(leased);
        assert!(store.clear().removed.contains(&key));
    }

    #[test]
    fn failed_multi_bundle_cache_releases_successful_development_leases() {
        let temp = tempdir().unwrap();
        let first = published(temp.path(), "gt", "tool", "dev");
        let mut bad = published(temp.path(), "gt", "other", "dev");
        bad.namespace = "invalid namespace".into();
        let store = Store::open(temp.path().join("store")).unwrap();
        let needed = HashSet::from([first.root.clone(), bad.root.clone()]);

        assert!(cache_bundles(
            vec![first.clone(), bad],
            &needed,
            &store,
            &envoy_store::Quiet
        )
        .is_err());
        fs::write(first.root.join("changed.txt"), "new").unwrap();
        let key = EntryKey::new("gt", "tool", "dev").unwrap();
        let refreshed = store
            .ensure_development(&key, &first.root, &envoy_store::Quiet, &|_| Ok(()))
            .expect("an abandoned lease must not block a retry");
        assert!(matches!(refreshed.outcome, Outcome::Filled { .. }));
    }

    #[test]
    fn warm_releases_development_leases_when_it_finishes() {
        let temp = tempdir().unwrap();
        let dev = published(temp.path(), "gt", "tool", "dev");
        let store = Store::open(temp.path().join("store")).unwrap();
        let report = warm(std::slice::from_ref(&dev), &store, &envoy_store::Quiet);
        assert_eq!(report.filled.len(), 1);
        fs::write(dev.root.join("changed.txt"), "new").unwrap();
        let key = EntryKey::new("gt", "tool", "dev").unwrap();
        let refreshed = store
            .ensure_development(&key, &dev.root, &envoy_store::Quiet, &|_| Ok(()))
            .expect("warming must not keep an in-use lease");
        assert!(matches!(refreshed.outcome, Outcome::Filled { .. }));
    }

    #[test]
    fn cached_dev_bundle_still_requires_its_original_source() {
        let temp = tempdir().unwrap();
        let dev = published(temp.path(), "gt", "tool", "dev");
        fs::write(
            dev.envoy_env().join("commands.json"),
            r#"{"run":{"environment":[],"alias":["tool"]}}"#,
        )
        .unwrap();
        let info = BundleInfo::new(dev.root.clone(), "tool".into(), "gt".into());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(std::slice::from_ref(&info));
        let settings = CacheSettings {
            root: temp.path().join("store"),
            ..settings(&[])
        };
        let (registry, cached) =
            cache_for_command(registry, Some(vec![info]), "run", None, &settings).unwrap();
        let cached = cached.unwrap();
        assert!(cached[0].root.starts_with(&settings.root));
        fs::rename(&dev.root, temp.path().join("unavailable")).unwrap();

        let error = cache_for_command(registry, Some(cached), "run", None, &settings)
            .expect_err("development source is mandatory");
        assert!(error.to_string().contains("gt:tool@dev"), "{error}");
    }

    #[test]
    fn rediscovered_development_cache_requires_the_recorded_source() {
        let temp = tempdir().unwrap();
        let source = published(temp.path(), "gt", "tool", "dev");
        let store = Store::open(temp.path().join("store")).unwrap();
        let key = EntryKey::new("gt", "tool", "dev").unwrap();
        let entry = store
            .ensure_development_identified(
                &key,
                &source.root,
                &envoy_store::Quiet,
                "gt:tool",
                &|_| Ok(()),
            )
            .unwrap();
        let cached_path = entry.path.clone();
        drop(entry);
        let from_scan = BundleInfo::new(cached_path.clone(), "tool".into(), "gt".into());
        let from_lookup = cached_copy(&store, "gt", "tool", "dev").unwrap();
        fs::rename(&source.root, temp.path().join("unavailable")).unwrap();

        for info in [from_scan, from_lookup] {
            let needed = HashSet::from([info.root.clone()]);
            let error = cache_bundles(vec![info], &needed, &store, &envoy_store::Quiet)
                .expect_err("the cached tree cannot stand in for its missing source");
            assert!(error.to_string().contains("gt:tool@dev"), "{error}");
        }
    }

    #[test]
    fn cached_version_only_development_bundle_retains_source_identity() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("gt").join("tool");
        fs::create_dir_all(root.join(".envoy")).unwrap();
        fs::write(root.join(".bundle"), r#"{"version":"dev"}"#).unwrap();
        let source = BundleInfo::new(root.clone(), "tool".into(), "gt".into());
        let store = Store::open(temp.path().join("store")).unwrap();
        let selected = HashSet::from([root.clone()]);
        let (cached, leases) =
            cache_published(vec![source], &selected, &store, &envoy_store::Quiet).unwrap();
        let cached_path = cached[0].root.clone();
        drop(leases);
        let discovered = BundleInfo::new(cached_path.clone(), "tool".into(), "gt".into());
        let found = cached_copy(&store, "gt", "tool", "dev").unwrap();

        for bundle in [discovered, found] {
            let selected = HashSet::from([bundle.root.clone()]);
            let (cached, leases) =
                cache_published(vec![bundle], &selected, &store, &envoy_store::Quiet)
                    .expect("version-only source retains its physical identity");
            assert_eq!(cached[0].source_identity(), "gt:tool");
            drop(leases);
        }
        fs::rename(&root, temp.path().join("missing")).unwrap();
        let bundle = BundleInfo::new(cached_path, "tool".into(), "gt".into());
        let selected = HashSet::from([bundle.root.clone()]);
        assert!(cache_published(vec![bundle], &selected, &store, &envoy_store::Quiet).is_err());
    }

    #[test]
    fn cached_development_without_source_identity_is_not_reused() {
        let temp = tempdir().unwrap();
        let source = published(temp.path(), "gt", "tool", "dev");
        let store = Store::open(temp.path().join("store")).unwrap();
        let selected = HashSet::from([source.root.clone()]);
        let (cached, leases) =
            cache_published(vec![source], &selected, &store, &envoy_store::Quiet).unwrap();
        let path = cached[0].root.clone();
        drop(leases);
        fs::remove_file(path.join(".store").join("dev-source-identity")).unwrap();

        assert!(cached_copy(&store, "gt", "tool", "dev").is_none());
        let discovered = BundleInfo::new(path.clone(), "tool".into(), "gt".into());
        let selected = HashSet::from([path]);
        let error = match cache_published(vec![discovered], &selected, &store, &envoy_store::Quiet)
        {
            Err(error) => error,
            Ok(_) => panic!("missing provenance must fail safely"),
        };
        assert!(error.to_string().contains("no recorded source identity"));
    }

    #[test]
    fn development_source_relocation_updates_recorded_provenance() {
        let temp = tempdir().unwrap();
        let first = published(&temp.path().join("first"), "gt", "tool", "dev");
        let second = published(&temp.path().join("second"), "gt", "tool", "dev");
        let store = Store::open(temp.path().join("store")).unwrap();
        for source in [&first, &second] {
            let selected = HashSet::from([source.root.clone()]);
            let (_, leases) =
                cache_published(vec![source.clone()], &selected, &store, &envoy_store::Quiet)
                    .unwrap();
            drop(leases);
        }
        let key = EntryKey::new("gt", "tool", "dev").unwrap();
        assert_eq!(
            PathBuf::from(store.lookup(&key).unwrap().source),
            second.root
        );
        assert_eq!(
            store.development_source_identity(&key).as_deref(),
            Some("gt:tool")
        );
    }

    #[test]
    fn warm_revalidates_the_source_of_metadata_only_bundles() {
        let temp = tempdir().expect("tempdir is created");
        let source = published(temp.path(), "gt", "tool", "1.0.0");
        let remembered = BundleInfo::from_compiled_snapshot(
            source.root.clone(),
            "tool".into(),
            "gt".into(),
            "1.0.0".into(),
            HashMap::new(),
            Vec::new(),
        );
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let report = warm(
            std::slice::from_ref(&remembered),
            &store,
            &envoy_store::Quiet,
        );
        assert_eq!(report.filled, vec!["gt:tool@1.0.0"]);
        assert!(report.failed.is_empty());

        fs::write(
            source.root.join(".bundle"),
            r#"{"bndlid":"gt:tool","version":"2.0.0"}"#,
        )
        .expect("change source version");
        let other_store = Store::open(temp.path().join("other-store")).expect("store opens");
        let report = warm(&[remembered], &other_store, &envoy_store::Quiet);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "gt:tool@1.0.0");
        assert!(report.failed[0].1.contains("identity or version changed"));
        assert!(report.filled.is_empty());
    }

    #[test]
    fn missing_snapshot_entries_only_include_omitted_published_versions() {
        let temp = tempdir().expect("tempdir is created");
        let bundle = BundleInfo::from_compiled_snapshot(
            temp.path().join("tool"),
            "tool".into(),
            "gt".into(),
            "1.0.0".into(),
            HashMap::new(),
            Vec::new(),
        );
        let unavailable = vec![
            "gt:tool@1.0.0".into(),
            "gt:tool@2.0.0".into(),
            "gt:checkout".into(),
        ];
        assert_eq!(
            missing_published_snapshot_bundles(&unavailable, &[bundle]),
            vec!["gt:tool@2.0.0"]
        );
    }

    /// Holds every fill at its start until `wanted` fills have started, so a
    /// test gets past that point only if the copies really overlap: a fill that
    /// has to give up waiting means the others were not running with it.
    struct Rendezvous {
        wanted: usize,
        started: Mutex<usize>,
        arrived: Condvar,
        gave_up: AtomicBool,
    }

    impl Rendezvous {
        fn new(wanted: usize) -> Self {
            Self {
                wanted,
                started: Mutex::new(0),
                arrived: Condvar::new(),
                gave_up: AtomicBool::new(false),
            }
        }
    }

    impl Observer for Rendezvous {
        fn started(&self, _key: &EntryKey, _files: u64, _bytes: u64) {
            let mut started = self.started.lock().expect("lock is held");
            *started += 1;
            self.arrived.notify_all();
            let (_held, waited) = self
                .arrived
                .wait_timeout_while(started, Duration::from_secs(10), |started| {
                    *started < self.wanted
                })
                .expect("lock is held");
            if waited.timed_out() {
                self.gave_up.store(true, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn bundles_are_copied_at_the_same_time_and_come_back_in_order() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let needed: HashSet<PathBuf> = bundles.iter().map(|bundle| bundle.root.clone()).collect();
        let together = Rendezvous::new(3);

        let cached = cache_bundles(bundles.clone(), &needed, &store, &together).unwrap();

        assert!(
            !together.gave_up.load(Ordering::SeqCst),
            "a bundle waited in vain for two others to be copied with it"
        );
        assert_eq!(cached.len(), bundles.len());
        for (original, now) in bundles.iter().zip(&cached) {
            assert_eq!(now.bndlid(), original.bndlid(), "the order is the stack's");
            assert!(
                now.root.starts_with(store.root()),
                "{} is cached",
                now.bndlid()
            );
        }
    }

    #[test]
    fn a_bundle_that_cannot_be_copied_does_not_stop_the_others() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let published: HashSet<PathBuf> =
            bundles.iter().map(|bundle| bundle.root.clone()).collect();
        // Gone between being found and being copied, as when a share drops.
        fs::remove_dir_all(&bundles[1].root).expect("a bundle is removed");

        let (cached, _leases) =
            cache_published(bundles.clone(), &published, &store, &envoy_store::Quiet).unwrap();

        assert_eq!(
            cached[1], bundles[1],
            "the one that failed stays where it was"
        );
        for index in [0, 2, 3] {
            assert!(
                cached[index].root.starts_with(store.root()),
                "{} is cached",
                cached[index].bndlid()
            );
        }
    }

    #[test]
    fn a_bundle_listed_twice_is_cached_once_and_both_entries_come_back() {
        let temp = tempdir().expect("tempdir is created");
        let mut bundles = studio(temp.path());
        // As when a root is listed twice, or two spellings name one bundle.
        bundles.insert(1, bundles[0].clone());
        let store = Store::open(temp.path().join("store")).expect("store opens");
        let needed: HashSet<PathBuf> = bundles.iter().map(|bundle| bundle.root.clone()).collect();
        let tally = Arc::new(Tally::default());

        let (together, counts) = (bundles.clone(), Arc::clone(&tally));
        let (sender, result) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(cache_bundles(together, &needed, &store, counts.as_ref()));
        });
        let cached = result
            .recv_timeout(Duration::from_secs(30))
            .expect("a bundle listed twice must not leave a fill waiting on its own process")
            .unwrap();

        assert_eq!(cached.len(), bundles.len());
        assert_eq!(cached[0].root, cached[1].root, "both are the one entry");
        assert_eq!(tally.started.load(Ordering::SeqCst), 4, "once per bundle");
        assert_eq!(
            tally.waited.load(Ordering::SeqCst),
            0,
            "no fill waited on another envoy, for there was none"
        );
    }

    /// Remembers what a fill said, and says it is shown, as a printer does.
    #[derive(Default)]
    struct Said(Mutex<Vec<String>>);

    impl Observer for Said {
        fn warning(&self, message: &str) -> bool {
            self.0
                .lock()
                .expect("lock is held")
                .push(message.to_string());
            true
        }
    }

    #[test]
    fn a_bundle_the_store_cannot_take_is_reported_through_the_observer() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let root = temp.path().join("store");
        let store = Store::open(&root).expect("store opens");
        // Fills are staged under .staging, which cannot be made while a file
        // is in its place.
        let staging = root.join(".staging");
        let _ = fs::remove_dir_all(&staging);
        fs::write(&staging, "in the way").expect("a file takes its place");
        let said = Said::default();

        let offered = offer(bundles[0].clone(), &store, &said);

        assert!(matches!(offered.result, Err(Stay::Failed(_))));
        assert_eq!(offered.bundle, bundles[0], "it stays where it was");
        let said = said.0.into_inner().expect("lock is free");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("Could not cache gt:tool@1.0.0, so it loads from"),
            "{said:?}"
        );
    }

    #[test]
    fn a_cached_bundle_that_no_longer_fits_stands_refused() {
        let temp = tempdir().expect("tempdir is created");
        let bundle = published(temp.path(), "gt", "tool", "1.0.0");
        let deepest = (0..12).fold(bundle.root.clone(), |path, level| {
            path.join(format!("nested_{level:05}"))
        });
        fs::create_dir_all(&deepest).expect("deep folders are created");
        fs::write(deepest.join("leaf.txt"), "deep").expect("leaf is written");
        let root = (0..9).fold(temp.path().join("store"), |path, level| {
            path.join(format!("deep_root_{level}"))
        });
        let on = Store::open(&root)
            .expect("store opens")
            .with_long_paths(LongPaths::On);
        let key = EntryKey::new("gt", "tool", "1.0.0").expect("key is valid");
        on.ensure(&key, &bundle.root, &envoy_store::Quiet)
            .expect("it is cached while long paths are on");
        let off = on.clone().with_long_paths(LongPaths::Off);

        assert_eq!(standing(&bundle, Some(&on)), Standing::Cached);
        assert!(
            matches!(standing(&bundle, Some(&off)), Standing::Refused(_)),
            "cached, but not served while long paths are off"
        );
    }

    #[test]
    fn a_bundle_that_does_not_fit_says_how_to_make_it_fit_while_long_paths_are_off() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let root = (0..20).fold(temp.path().join("store"), |path, level| {
            path.join(format!("deep_root_{level}"))
        });
        let store = Store::open(&root)
            .expect("store opens")
            .with_long_paths(LongPaths::Off);
        let said = Said::default();

        let offered = offer(bundles[0].clone(), &store, &said);

        assert!(matches!(offered.result, Err(Stay::Failed(_))));
        let said = said.0.into_inner().expect("lock is free");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("ENVOY_CACHE_ROOT"), "{said:?}");
        assert!(said[0].contains("Windows long paths"), "{said:?}");
    }

    #[test]
    fn long_paths_are_only_suggested_where_turning_them_on_would_help() {
        for raisable in [LongPaths::Off, LongPaths::Unknown] {
            assert!(path_too_long_advice(raisable, false).contains("Windows long paths"));
            // A cap holds the limit down whatever Windows allows.
            let capped = path_too_long_advice(raisable, true);
            assert!(capped.contains("ENVOY_CACHE_ROOT"), "{capped}");
            assert!(!capped.contains("long paths"), "{capped}");
        }
        for other in [LongPaths::On, LongPaths::NotWindows] {
            for capped in [false, true] {
                let advice = path_too_long_advice(other, capped);
                assert!(advice.contains("ENVOY_CACHE_ROOT"), "{advice}");
                assert!(!advice.contains("long paths"), "{advice}");
            }
        }
    }

    #[test]
    fn a_bundle_the_cap_refuses_names_the_cap_and_does_not_suggest_long_paths() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let root = (0..20).fold(temp.path().join("store"), |path, level| {
            path.join(format!("deep_root_{level}"))
        });
        // Long paths are on, so only the cap can refuse a path this deep.
        let store = Store::open(&root)
            .expect("store opens")
            .with_long_paths(LongPaths::On)
            .with_path_cap(PathCap::Limit(200));
        let said = Said::default();

        let offered = offer(bundles[0].clone(), &store, &said);

        assert!(matches!(offered.result, Err(Stay::Failed(_))));
        let said = said.0.into_inner().expect("lock is free");
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("the limit is 200 (set by ENVOY_CACHE_MAX_PATH)"),
            "{said:?}"
        );
        assert!(said[0].contains("ENVOY_CACHE_ROOT"), "{said:?}");
        assert!(!said[0].contains("long paths"), "{said:?}");
    }

    /// Counts what fills report.
    #[derive(Default)]
    struct Tally {
        started: AtomicUsize,
        waited: AtomicUsize,
    }

    impl Observer for Tally {
        fn waiting(&self, _key: &EntryKey) {
            self.waited.fetch_add(1, Ordering::SeqCst);
        }

        fn started(&self, _key: &EntryKey, _files: u64, _bytes: u64) {
            self.started.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn work_done_in_parallel_comes_back_in_the_order_it_was_given() {
        // The earlier an item, the longer it takes, so the last finishes first.
        let results = in_parallel((0..8_u64).collect(), 4, |n| {
            thread::sleep(Duration::from_millis((8 - n) * 5));
            n * 2
        });
        assert_eq!(results, [0, 2, 4, 6, 8, 10, 12, 14]);

        assert_eq!(in_parallel(Vec::<u64>::new(), 4, |n| n), Vec::<u64>::new());
        assert_eq!(in_parallel(vec![1_u64, 2, 3], 1, |n| n + 1), [2, 3, 4]);
    }

    #[test]
    fn warming_a_command_copies_only_what_it_needs() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let mut registry = CommandRegistry::empty();
        registry.load_from_bundles(&bundles);
        let store = Store::open(temp.path().join("store")).expect("store opens");

        let report = warm_command(
            &registry,
            &bundles,
            "run",
            None,
            &store,
            &envoy_store::Quiet,
        );

        assert_eq!(report.filled.len(), 3, "tool, globals and lib, not other");
        assert!(!report.filled.contains(&"ext:other@3.0.0".to_string()));
    }

    #[test]
    fn standing_tells_each_kind_of_bundle_apart_without_creating_a_store() {
        let temp = tempdir().expect("tempdir is created");
        let bundles = studio(temp.path());
        let root = temp.path().join("store");

        assert_eq!(standing(&bundles[0], None), Standing::NotCachedYet);
        let store = Store::open(&root).expect("store opens");
        assert_eq!(standing(&bundles[0], Some(&store)), Standing::NotCachedYet);
        warm(&bundles[..1], &store, &envoy_store::Quiet);
        assert_eq!(standing(&bundles[0], Some(&store)), Standing::Cached);

        let checkout = temp.path().join("gt").join("dev");
        fs::create_dir_all(checkout.join(".envoy")).expect("checkout is created");
        let checkout = BundleInfo::new(checkout, "dev".to_string(), "gt".to_string());
        assert!(matches!(
            standing(&checkout, Some(&store)),
            Standing::NotCacheable(reason) if reason.contains("no .bundle marker")
        ));
    }

    #[test]
    fn a_flag_can_override_where_and_whether_to_cache_and_prune() {
        let base = settings(&[]);

        let changed = base
            .clone()
            .with_enabled(Some(false), "--cache")
            .with_root(Some(PathBuf::from("/elsewhere")))
            .with_prune(false);

        assert!(!changed.enabled);
        assert_eq!(changed.enabled_by, "--cache");
        assert_eq!(changed.root, PathBuf::from("/elsewhere"));
        assert!(!changed.prune);

        let untouched = base.clone().with_enabled(None, "--cache").with_root(None);
        assert_eq!(untouched, base, "no flag means no change");
        assert!(base.prune, "pruning is on unless told otherwise");
    }
}
