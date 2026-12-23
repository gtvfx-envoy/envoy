use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{EnvoyError, Result};

use super::bndlid::{is_bndlid, parse_bndlid, resolve_bndlid};
use super::identity::bundle_identity;
use super::util::{json_value_to_string, json_value_truthy, resolve_input_path};

/// Information about a discovered bundle.
#[derive(Clone, Eq, PartialEq)]
pub struct BundleInfo {
    /// Bundle root directory.
    pub root: PathBuf,
    /// Bundle name.
    pub name: String,
    /// Bundle namespace.
    pub namespace: String,
    envoy_env: PathBuf,
    env_files: HashMap<String, PathBuf>,
    compiled_env: HashMap<String, String>,
    compiled_inventory: Option<Vec<String>>,
    metadata_only_version: Option<String>,
    dev_source: Option<PathBuf>,
    source_identity: String,
}

impl BundleInfo {
    /// Create bundle metadata for a discovered bundle root.
    pub fn new(root: PathBuf, name: String, namespace: String) -> Self {
        let envoy_env = root.join(super::BUNDLE_ENV_DIR);
        let env_files = Self::index_env_files_for(&envoy_env);
        let source_identity = bundle_identity(&root).bndlid();
        let dev_source = fs::read_to_string(root.join(super::BUNDLE_MARKER_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|version| version == super::BUNDLE_DEV)
            .map(|_| root.clone());

        Self {
            root,
            name,
            namespace,
            envoy_env,
            env_files,
            compiled_env: HashMap::new(),
            compiled_inventory: None,
            metadata_only_version: None,
            dev_source,
            source_identity,
        }
    }

    /// Return the namespaced bundle identifier.
    pub fn bndlid(&self) -> String {
        format!("{}:{}", self.namespace, self.name)
    }

    pub(crate) fn owner_of_path<'a>(bundles: &'a [Self], path: &Path) -> Option<&'a Self> {
        bundles
            .iter()
            .filter(|bundle| path.starts_with(&bundle.root))
            .max_by_key(|bundle| bundle.root.as_os_str().len())
    }

    /// Return the `.envoy/` directory for this bundle.
    pub fn envoy_env(&self) -> &Path {
        &self.envoy_env
    }

    /// Return all indexed `.json` files in `.envoy/`.
    pub fn env_files(&self) -> &HashMap<String, PathBuf> {
        &self.env_files
    }

    /// Environment file contents supplied by validated compiled Stack metadata.
    pub fn compiled_env(&self) -> &HashMap<String, String> {
        &self.compiled_env
    }

    pub(crate) fn compiled_inventory(&self) -> Option<&[String]> {
        self.compiled_inventory.as_deref()
    }

    /// Whether only compiled metadata remains available for this Bundle.
    pub fn is_metadata_only(&self) -> bool {
        self.metadata_only_version.is_some()
    }

    pub(crate) fn dev_source(&self) -> Option<&Path> {
        self.dev_source.as_deref()
    }

    pub(crate) fn source_identity(&self) -> &str {
        &self.source_identity
    }

    pub(crate) fn with_source_identity(mut self, identity: String) -> Self {
        self.source_identity = identity;
        self
    }

    pub(crate) fn current_cache_version(&self) -> String {
        let version = Bundle::from_info(self.clone()).version();
        if self
            .dev_source
            .as_ref()
            .is_some_and(|source| source != &self.root || version == super::BUNDLE_CHECKOUT)
        {
            super::BUNDLE_DEV.to_string()
        } else {
            version
        }
    }

    pub(crate) fn from_compiled_snapshot(
        root: PathBuf,
        name: String,
        namespace: String,
        version: String,
        contents: HashMap<String, String>,
        inventory: Vec<String>,
    ) -> Self {
        let envoy_env = root.join(super::BUNDLE_ENV_DIR);
        let dev_source = (version == super::BUNDLE_DEV).then(|| root.clone());
        let source_identity = format!("{namespace}:{name}");
        let mut bundle = Self {
            root,
            name,
            namespace,
            envoy_env,
            env_files: HashMap::new(),
            compiled_env: HashMap::new(),
            compiled_inventory: None,
            metadata_only_version: Some(version),
            dev_source,
            source_identity,
        };
        bundle.set_compiled_metadata(contents, inventory);
        bundle
    }

    /// Attach environment contents from validated compiled Stack metadata.
    #[cfg(test)]
    pub(crate) fn set_compiled_env(&mut self, contents: HashMap<String, String>) {
        let inventory = contents.keys().cloned().collect();
        self.set_compiled_metadata(contents, inventory);
    }

    /// Attach validated contents and the complete published JSON filename inventory.
    pub(crate) fn set_compiled_metadata(
        &mut self,
        contents: HashMap<String, String>,
        inventory: Vec<String>,
    ) {
        for name in &inventory {
            self.env_files
                .entry(name.clone())
                .or_insert_with(|| self.envoy_env.join(name));
        }
        self.compiled_env = contents;
        self.compiled_inventory = Some(inventory);
    }

    /// Return this Bundle with a different root, preserving compiled metadata.
    pub(crate) fn at_root(&self, root: PathBuf) -> Self {
        let refreshes_source = self
            .dev_source
            .as_ref()
            .map_or(root == self.root, |source| source == &root);
        let mut bundle = Self::new(root, self.name.clone(), self.namespace.clone());
        bundle.source_identity.clone_from(&self.source_identity);
        if !refreshes_source {
            bundle.dev_source.clone_from(&self.dev_source);
        }
        if let Some(inventory) = &self.compiled_inventory {
            bundle.set_compiled_metadata(self.compiled_env.clone(), inventory.clone());
        }
        bundle
    }

    pub(crate) fn at_cached_root(&self, root: PathBuf, source: Option<PathBuf>) -> Self {
        let mut bundle = self.at_root(root);
        bundle.dev_source = source;
        bundle
    }

    pub(crate) fn without_compiled(mut self) -> Self {
        if self.compiled_inventory.is_some() {
            self.env_files = Self::index_env_files_for(&self.envoy_env);
            self.compiled_env.clear();
            self.compiled_inventory = None;
        }
        self
    }

    /// Whether a file requires its Bundle to be available on disk.
    pub(crate) fn env_file_needs_bundle(&self, path: &Path) -> bool {
        path.strip_prefix(self.envoy_env())
            .ok()
            .and_then(Path::to_str)
            .and_then(|name| self.compiled_env.get(name))
            .is_none_or(|contents| {
                // Escapes can hide special-variable names without changing the raw text.
                contents.contains("\\u")
                    || [
                        "__BUNDLE__",
                        "__BUNDLE_ENV__",
                        "__BUNDLE_NAME__",
                        "__FILE__",
                    ]
                    .iter()
                    .any(|token| contents.contains(token))
            })
    }

    /// Re-scan `.envoy/` and index all `.json` files by filename.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn index_env_files(&self) -> HashMap<String, PathBuf> {
        Self::index_env_files_for(&self.envoy_env)
    }

    fn index_env_files_for(envoy_env: &Path) -> HashMap<String, PathBuf> {
        if !envoy_env.is_dir() {
            return HashMap::new();
        }

        let Ok(read_dir) = fs::read_dir(envoy_env) else {
            return HashMap::new();
        };

        let mut files = HashMap::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension() == Some(OsStr::new("json")) {
                if let Some(file_name) = path.file_name().and_then(OsStr::to_str) {
                    files.insert(file_name.to_string(), path);
                }
            }
        }

        files
    }
}

impl fmt::Debug for BundleInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "BundleInfo(bndlid='{}', root={})",
            self.bndlid(),
            self.root.display()
        )
    }
}

impl fmt::Display for BundleInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.name, self.root.display())
    }
}

/// A discovered envoy bundle.
#[derive(Clone, Eq, PartialEq)]
pub struct Bundle {
    info: BundleInfo,
}

impl Bundle {
    /// Construct a bundle from a bundle ID or filesystem path.
    ///
    /// A bundle ID keeps the ID it was resolved from. A path takes its
    /// identity from [`bundle_identity`](super::bundle_identity); `namespace`,
    /// when given, replaces the namespace of a path (it is ignored for a
    /// bundle ID, which already carries one).
    pub fn new(spec: impl AsRef<Path>, namespace: Option<&str>) -> Result<Self> {
        let spec_path = spec.as_ref();
        let raw_spec = spec_path.as_os_str().to_string_lossy().into_owned();

        let (root, namespace, name, source_identity) = if is_bndlid(&raw_spec) {
            let (namespace, name) = parse_bndlid(&raw_spec)
                .expect("bundle-id regex must parse after is_bndlid() succeeds");
            let root = resolve_bndlid(&raw_spec)?;
            let source_identity = bundle_identity(&root).bndlid();
            (root, namespace, name, source_identity)
        } else {
            let root = resolve_input_path(spec_path);
            if !root.is_dir() {
                return Err(EnvoyError::Validation(format!(
                    "Bundle path does not exist: {}",
                    root.display()
                )));
            }
            if !root.join(super::BUNDLE_ENV_DIR).is_dir() {
                return Err(EnvoyError::Validation(format!(
                    "Not a valid bundle (no {}/): {}",
                    super::BUNDLE_ENV_DIR,
                    root.display()
                )));
            }

            let identity = bundle_identity(&root);
            let source_identity = identity.bndlid();
            let namespace = namespace
                .map(ToOwned::to_owned)
                .unwrap_or(identity.namespace);

            (root, namespace, identity.name, source_identity)
        };

        Ok(Self {
            info: BundleInfo::new(root, name, namespace).with_source_identity(source_identity),
        })
    }

    /// Construct a bundle directly from cached discovery info.
    pub(crate) fn from_info(info: BundleInfo) -> Self {
        Self { info }
    }

    pub(crate) fn refreshed_info(&self) -> BundleInfo {
        if self.info.is_metadata_only() {
            self.info.clone()
        } else {
            self.info.at_root(self.info.root.clone())
        }
    }

    /// Return the bundle name.
    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// Return the bundle namespace.
    pub fn namespace(&self) -> &str {
        &self.info.namespace
    }

    /// Return the namespaced bundle identifier.
    pub fn bndlid(&self) -> String {
        self.info.bndlid()
    }

    /// Return the bundle version.
    ///
    /// Production bundles read `version` from the `.bundle` marker file.
    /// Checkout bundles return [`BUNDLE_CHECKOUT`].
    pub fn version(&self) -> String {
        if let Some(version) = &self.info.metadata_only_version {
            return version.clone();
        }
        let marker = self.info.root.join(super::BUNDLE_MARKER_FILE);
        let Ok(text) = fs::read_to_string(marker) else {
            return String::from(super::BUNDLE_CHECKOUT);
        };
        let Ok(data) = serde_json::from_str::<Value>(&text) else {
            return String::from(super::BUNDLE_CHECKOUT);
        };

        match data.get("version") {
            Some(value) if json_value_truthy(value) => json_value_to_string(value),
            _ => String::from(super::BUNDLE_CHECKOUT),
        }
    }

    /// Return `true` when the bundle is a published bundle directory.
    pub fn is_production(&self) -> bool {
        self.info.is_metadata_only() || self.info.root.join(super::BUNDLE_MARKER_FILE).is_file()
    }

    /// Return `true` when the bundle is a checkout bundle.
    pub fn is_checkout(&self) -> bool {
        !self.is_production()
    }

    pub(crate) fn compiled_env(&self) -> &HashMap<String, String> {
        self.info.compiled_env()
    }

    pub(crate) fn compiled_inventory(&self) -> Option<&[String]> {
        self.info.compiled_inventory()
    }

    pub(crate) fn is_metadata_only(&self) -> bool {
        self.info.is_metadata_only()
    }

    /// Return the bundle root directory.
    pub fn path(&self) -> &Path {
        &self.info.root
    }

    /// Return the bundle `.envoy/` directory.
    pub fn envoy_env(&self) -> &Path {
        self.info.envoy_env()
    }

    /// Return all indexed `.json` files in `.envoy/`.
    pub fn env_files(&self) -> HashMap<String, PathBuf> {
        self.info.env_files().clone()
    }

    /// Return the sorted command names defined in `commands.json`.
    ///
    /// Invalid or missing files return an empty list, matching Python.
    pub fn commands(&self) -> Vec<String> {
        let commands_file = self.info.envoy_env().join("commands.json");
        let text = match self.info.compiled_env().get("commands.json") {
            Some(contents) => contents.clone(),
            None => match fs::read_to_string(commands_file) {
                Ok(contents) => contents,
                Err(_) => return Vec::new(),
            },
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return Vec::new();
        };
        let Value::Object(object) = value else {
            return Vec::new();
        };

        let mut commands = object.keys().cloned().collect::<Vec<_>>();
        commands.sort();
        commands
    }
}

impl fmt::Debug for Bundle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Bundle(bndlid='{}', path={})",
            self.bndlid(),
            self.path().display()
        )
    }
}

impl fmt::Display for Bundle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}
