//! Portable, optional compiled Stack metadata.
//!
//! Decoding checks the envelope and Stack bytes only. Before using any decoded
//! data, callers must validate the decoded envelope against the final,
//! ordered runtime Bundle list. Live bundles always remain disk-backed.
//! A missing compiled environment file is not proof of absence: in particular,
//! a live command can introduce a new reference to a published bundle's file.
//! Published inventories allow offline callers to distinguish an absent file
//! from one whose contents must be obtained from the Bundle or its cache.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::discovery::{
    bundle_identity, is_bndlid, BundleInfo, IdentitySource, BUNDLE_CHECKOUT, BUNDLE_DEV,
};
use crate::error::{EnvoyError, Result};
use crate::json_util::parse_json_with_comments;
use crate::stack::Stack;

const MAGIC: &[u8] = b"ENVSTK\0\x03";
const DIGEST_LEN: usize = 32;
/// Maximum encoded sidecar and individual input size.
pub const MAX_SIDECAR_SIZE: usize = 16 * 1024 * 1024;
const MAX_BUNDLES: usize = 4096;
const MAX_FILES: usize = 16384;

/// An envelope whose Bundle identities have not yet been validated.
pub struct DecodedStack(Payload);

/// Validated metadata; the bundle vector has the same order as the Stack.
#[derive(Clone, Debug)]
pub struct CompiledStack(Payload);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Payload {
    stack_sha256: [u8; DIGEST_LEN],
    bundles: Vec<CompiledBundle>,
}

/// Published contents are raw JSON text, never expanded or platform-selected.
/// Values are only accessible after validating a [`DecodedStack`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompiledBundle {
    /// A checkout, whose contents and identity must be resolved at runtime.
    Live,
    /// Immutable published metadata. The map contains only selected contents;
    /// `json_files` inventories all top-level `.envoy` JSON files, including
    /// `commands.json`, without embedding unrelated file contents.
    Published {
        bndlid: String,
        version: String,
        commands: Option<String>,
        json_files: BTreeSet<String>,
        env_files: BTreeMap<String, String>,
    },
}

/// Where a validated runtime file must be obtained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetadataSource<'a> {
    /// Raw compiled contents; retain the final runtime path for expansion.
    Compiled(&'a str),
    /// Read the file from the runtime Bundle or its cache.
    Live,
    /// The published Bundle's inventory confirms that the file is absent.
    Absent,
}

fn invalid(message: impl Into<String>) -> EnvoyError {
    EnvoyError::Validation(format!("compiled Stack: {}", message.into()))
}

fn hash(bytes: &[u8]) -> [u8; DIGEST_LEN] {
    Sha256::digest(bytes).into()
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|source| EnvoyError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    file.take((MAX_SIDECAR_SIZE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|source| EnvoyError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > MAX_SIDECAR_SIZE {
        return Err(invalid(format!("input too large: {}", path.display())));
    }
    Ok(bytes)
}

fn raw_file(path: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(path).map_err(|source| EnvoyError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(invalid(format!("not a regular file: {}", path.display())));
    }
    String::from_utf8(read_bounded(path)?)
        .map_err(|_| invalid(format!("file is not UTF-8: {}", path.display())))
}

fn json(text: &str) -> Result<Value> {
    parse_json_with_comments(text).map_err(|error| invalid(format!("invalid JSON: {error}")))
}

// Filenames must be portable single components and cannot name commands.json.
fn filename(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    !reserved
        && !name.is_empty()
        && name != "."
        && name != ".."
        && name.ends_with(".json")
        && !name.eq_ignore_ascii_case("commands.json")
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

pub(crate) fn json_filename(name: &str) -> bool {
    name == "commands.json" || filename(name)
}

fn inventory(env_dir: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut portable_names = BTreeSet::new();
    for item in fs::read_dir(env_dir).map_err(|source| EnvoyError::Io {
        path: env_dir.to_path_buf(),
        source,
    })? {
        let item = item.map_err(|source| EnvoyError::Io {
            path: env_dir.to_path_buf(),
            source,
        })?;
        let path = item.path();
        let filename = item.file_name();
        if filename.to_str().is_some_and(|name| {
            name != "commands.json" && name.eq_ignore_ascii_case("commands.json")
        }) {
            return Err(invalid(format!(
                "noncanonical commands filename: {}",
                path.display()
            )));
        }
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let metadata = fs::metadata(&path).map_err(|source| EnvoyError::Io {
            path: path.clone(),
            source,
        })?;
        if !metadata.is_file() {
            continue;
        }
        let name = filename
            .into_string()
            .map_err(|_| invalid("non-UTF-8 JSON filename"))?;
        if !json_filename(&name) || !portable_names.insert(name.to_ascii_lowercase()) {
            return Err(invalid("non-portable or ambiguous JSON filename"));
        }
        names.insert(name);
        if names.len() > MAX_FILES {
            return Err(invalid("too many JSON filenames"));
        }
    }
    Ok(names)
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version != BUNDLE_CHECKOUT
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn valid_compiled_bndlid(bndlid: &str) -> bool {
    if is_bndlid(bndlid) {
        return true;
    }
    // Older publishers encoded each hyphen as a colon; preserve the exact ID.
    let Some((namespace, name)) = bndlid.split_once(':') else {
        return false;
    };
    name.contains(':')
        && name.split(':').all(|part| !part.is_empty())
        && is_bndlid(&format!("{namespace}:{}", name.replace(':', "-")))
}

fn collect_environment(value: &Value, files: &mut BTreeSet<String>) -> Result<()> {
    let entries = value
        .as_array()
        .ok_or_else(|| invalid("environment must be an array"))?;
    for entry in entries {
        let entry = entry
            .as_str()
            .ok_or_else(|| invalid("environment entry must be a string"))?;
        if entry.is_empty()
            || entry
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
        {
            return Err(invalid("unsafe environment entry"));
        }
        if entry.contains('.') {
            if !filename(entry) {
                return Err(invalid(format!(
                    "unsupported environment filename: {entry:?}"
                )));
            }
            files.insert(entry.to_owned());
            if files.len() > MAX_FILES {
                return Err(invalid("too many environment filenames"));
            }
        }
    }
    Ok(())
}

fn collect_commands(text: &str, files: &mut BTreeSet<String>) -> Result<()> {
    let root = json(text)?;
    let commands = root
        .as_object()
        .ok_or_else(|| invalid("commands must be an object"))?;
    for command in commands.values() {
        let command = command
            .as_object()
            .ok_or_else(|| invalid("invalid command definition"))?;
        collect_environment(
            command
                .get("environment")
                .ok_or_else(|| invalid("missing command environment"))?,
            files,
        )?;
        if let Some(platforms) = command.get("platforms") {
            let platforms = platforms
                .as_object()
                .ok_or_else(|| invalid("invalid platforms"))?;
            for platform in platforms.values() {
                let platform = platform
                    .as_object()
                    .ok_or_else(|| invalid("invalid platform override"))?;
                if let Some(environment) = platform.get("environment") {
                    collect_environment(environment, files)?;
                }
                if let Some(architectures) = platform.get("architectures") {
                    for arch in architectures
                        .as_object()
                        .ok_or_else(|| invalid("invalid architectures"))?
                        .values()
                    {
                        let arch = arch
                            .as_object()
                            .ok_or_else(|| invalid("invalid architecture override"))?;
                        if let Some(environment) = arch.get("environment") {
                            collect_environment(environment, files)?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn identity(bundle: &BundleInfo) -> Result<Option<(String, String)>> {
    let marker = bundle.root.join(".bundle");
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(EnvoyError::Io {
                path: marker,
                source,
            })
        }
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(invalid("invalid Bundle marker"))
        }
        Ok(_) => {}
    }
    let text = raw_file(&marker)?;
    let marker_json: Value =
        serde_json::from_str(&text).map_err(|e| invalid(format!("invalid Bundle marker: {e}")))?;
    let version = marker_json
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| valid_version(s))
        .ok_or_else(|| invalid("published Bundle has no valid version"))?;
    let id = bundle_identity(&bundle.root);
    let bndlid = bundle.bndlid();
    if id.source != IdentitySource::Marker
        || id.bndlid() != bndlid
        || !valid_compiled_bndlid(&bndlid)
    {
        return Err(invalid("published Bundle has no valid marker identity"));
    }
    Ok(Some((bndlid, version.to_owned())))
}

/// A decoded sidecar does not match the final runtime Bundle list.
#[derive(Debug)]
pub struct BundleMismatch(String);

impl std::fmt::Display for BundleMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "compiled Stack Bundle mismatch: {}", self.0)
    }
}

impl std::error::Error for BundleMismatch {}

impl DecodedStack {
    /// Validate the complete, final Bundle list after overrides or relocation.
    /// A mismatch rejects all compiled data. Live entries always remain live.
    pub fn validate(
        self,
        entries: &[BundleInfo],
    ) -> std::result::Result<CompiledStack, BundleMismatch> {
        if entries.len() != self.0.bundles.len() {
            return Err(BundleMismatch("Bundle count mismatch".into()));
        }
        for (saved, entry) in self.0.bundles.iter().zip(entries) {
            if matches!(saved, CompiledBundle::Live) {
                continue;
            }
            let current = identity(entry).map_err(|error| BundleMismatch(error.to_string()))?;
            match (saved, current) {
                (
                    CompiledBundle::Published {
                        bndlid, version, ..
                    },
                    Some((id, ver)),
                ) if *bndlid == id && *version == ver => {}
                _ => return Err(BundleMismatch("Bundle identity or version mismatch".into())),
            }
        }
        Ok(CompiledStack(self.0))
    }
}

impl CompiledStack {
    /// Validated metadata in runtime Bundle order.
    pub fn bundles(&self) -> &[CompiledBundle] {
        &self.0.bundles
    }

    /// Resolve a command file by Bundle position; `None` means invalid index.
    pub fn commands(&self, index: usize) -> Option<MetadataSource<'_>> {
        Some(match self.0.bundles.get(index)? {
            CompiledBundle::Live => MetadataSource::Live,
            CompiledBundle::Published {
                commands: Some(text),
                ..
            } => MetadataSource::Compiled(text),
            CompiledBundle::Published { commands: None, .. } => MetadataSource::Absent,
        })
    }

    /// Resolve an environment filename by Bundle position.
    ///
    /// `None` means an invalid position or filename. An inventoried file
    /// without compiled contents must be read live, or fail if unavailable.
    pub fn env_file(&self, index: usize, name: &str) -> Option<MetadataSource<'_>> {
        if !filename(name) {
            return None;
        }
        Some(match self.0.bundles.get(index)? {
            CompiledBundle::Live => MetadataSource::Live,
            CompiledBundle::Published {
                json_files,
                env_files,
                ..
            } => match env_files.get(name) {
                Some(text) => MetadataSource::Compiled(text),
                None if json_files.contains(name) => MetadataSource::Live,
                None => MetadataSource::Absent,
            },
        })
    }
}

/// Compile the exact Stack file and the selected published Bundle metadata.
pub fn compile(stack_path: &Path) -> Result<Vec<u8>> {
    let stack_bytes = read_bounded(stack_path)?;
    let stack = Stack::new(stack_path)?;
    let entries = stack.bundle_entries()?;
    let bundle_infos = stack.bundle_infos_live()?;
    if entries.len() > MAX_BUNDLES {
        return Err(invalid("too many Bundles"));
    }
    let mut bundles = Vec::with_capacity(entries.len());
    let mut total_bytes = 0usize;
    let mut total_files = 0usize;
    let mut total_names = 0usize;
    let mut selected = BTreeSet::new();
    selected.insert("global_env.json".to_string());
    for (entry, info) in entries.iter().zip(&bundle_infos) {
        if entry.bundle.version() == BUNDLE_DEV {
            return Err(invalid(format!(
                "Bundle {}@{BUNDLE_DEV} is mutable; publish the Stack with --no-compile",
                info.bndlid()
            )));
        }
        let Some((bndlid, version)) = identity(info)? else {
            bundles.push(CompiledBundle::Live);
            continue;
        };
        if version == BUNDLE_DEV {
            return Err(invalid(format!(
                "Bundle {bndlid}@{BUNDLE_DEV} is mutable; publish the Stack with --no-compile"
            )));
        }
        let env_dir = entry.bundle.path().join(".envoy");
        let env_meta = fs::symlink_metadata(&env_dir).map_err(|source| EnvoyError::Io {
            path: env_dir,
            source,
        })?;
        if !env_meta.file_type().is_dir() {
            return Err(invalid("Bundle environment directory is not a directory"));
        }
        let env_dir = entry.bundle.path().join(".envoy");
        let json_files = inventory(&env_dir)?;
        let index = entry.bundle.env_files();
        if index.len() != json_files.len() || index.keys().any(|name| !json_files.contains(name)) {
            return Err(invalid(
                "Bundle JSON inventory changed or could not be indexed",
            ));
        }
        total_names = total_names.saturating_add(json_files.len());
        total_bytes = total_bytes.saturating_add(json_files.iter().map(String::len).sum::<usize>());
        if total_names > MAX_FILES || total_bytes > MAX_SIDECAR_SIZE {
            return Err(invalid("JSON inventory too large"));
        }
        let commands = if let Some(path) = index.get("commands.json") {
            if path != &env_dir.join("commands.json") {
                return Err(invalid("unexpected commands path"));
            }
            let text = raw_file(path)?;
            total_bytes = total_bytes.saturating_add(text.len());
            if total_bytes > MAX_SIDECAR_SIZE {
                return Err(invalid("metadata too large"));
            }
            collect_commands(&text, &mut selected)?;
            Some(text)
        } else {
            None
        };
        bundles.push(CompiledBundle::Published {
            bndlid,
            version,
            commands,
            json_files,
            env_files: BTreeMap::new(),
        });
    }
    if selected.len().saturating_mul(bundles.len()) > 65_536 {
        return Err(invalid("too many Bundle and filename combinations"));
    }
    for (saved, entry) in bundles.iter_mut().zip(&entries) {
        if let CompiledBundle::Published { env_files, .. } = saved {
            let index = entry.bundle.env_files();
            for name in &selected {
                if let Some(path) = index.get(name) {
                    if path != &entry.bundle.path().join(".envoy").join(name) {
                        return Err(invalid("unexpected environment file path"));
                    }
                    let text = raw_file(path)?;
                    total_files += 1;
                    total_bytes = total_bytes.saturating_add(text.len());
                    if total_bytes > MAX_SIDECAR_SIZE || total_files > MAX_FILES {
                        return Err(invalid("metadata too large"));
                    }
                    let value = json(&text)?;
                    if !value.is_object() && !value.is_array() {
                        return Err(invalid("environment JSON must be an object or array"));
                    }
                    env_files.insert(name.clone(), text);
                }
            }
        }
    }
    if read_bounded(stack_path)? != stack_bytes {
        return Err(invalid("Stack changed while compiling"));
    }
    let compiled = Payload {
        stack_sha256: hash(&stack_bytes),
        bundles,
    };
    DecodedStack(compiled.clone())
        .validate(&bundle_infos)
        .map_err(|error| invalid(error.to_string()))?;
    encode(&compiled)
}

fn encode(compiled: &Payload) -> Result<Vec<u8>> {
    let payload =
        serde_json::to_vec(compiled).map_err(|e| invalid(format!("serialization: {e}")))?;
    if payload.len() > MAX_SIDECAR_SIZE - MAGIC.len() - DIGEST_LEN {
        return Err(invalid("sidecar too large"));
    }
    let mut bytes = Vec::with_capacity(MAGIC.len() + payload.len() + DIGEST_LEN);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(&hash(&bytes));
    Ok(bytes)
}

/// Decode and validate the envelope against the exact source Stack bytes.
pub fn decode(bytes: &[u8], stack_bytes: &[u8]) -> Result<DecodedStack> {
    if bytes.len() > MAX_SIDECAR_SIZE
        || stack_bytes.len() > MAX_SIDECAR_SIZE
        || bytes.len() <= MAGIC.len() + DIGEST_LEN
        || !bytes.starts_with(MAGIC)
    {
        return Err(invalid("invalid sidecar header or size"));
    }
    let end = bytes.len() - DIGEST_LEN;
    if hash(&bytes[..end]).as_slice() != &bytes[end..] {
        return Err(invalid("sidecar checksum mismatch"));
    }
    let data: Payload = serde_json::from_slice(&bytes[MAGIC.len()..end])
        .map_err(|e| invalid(format!("invalid payload: {e}")))?;
    if data.stack_sha256 != hash(stack_bytes) || data.bundles.len() > MAX_BUNDLES {
        return Err(invalid("Stack mismatch or too many Bundles"));
    }
    let mut selected = BTreeSet::from(["global_env.json".to_string()]);
    for bundle in &data.bundles {
        if let CompiledBundle::Published {
            bndlid,
            version,
            commands,
            ..
        } = bundle
        {
            if !valid_compiled_bndlid(bndlid) || !valid_version(version) || version == BUNDLE_DEV {
                return Err(invalid("invalid published identity"));
            }
            if let Some(commands) = commands {
                collect_commands(commands, &mut selected)?;
            }
        }
    }
    let mut file_count = 0usize;
    let mut name_count = 0usize;
    for bundle in &data.bundles {
        if let CompiledBundle::Published {
            commands,
            json_files,
            env_files,
            ..
        } = bundle
        {
            name_count = name_count
                .checked_add(json_files.len())
                .ok_or_else(|| invalid("too many JSON filenames"))?;
            if name_count > MAX_FILES {
                return Err(invalid("too many JSON filenames"));
            }
            let mut portable_names = BTreeSet::new();
            if commands.is_some() != json_files.contains("commands.json")
                || json_files.iter().any(|name| {
                    !json_filename(name) || !portable_names.insert(name.to_ascii_lowercase())
                })
            {
                return Err(invalid("invalid JSON inventory"));
            }
            file_count = file_count
                .checked_add(env_files.len())
                .ok_or_else(|| invalid("too many files"))?;
            if file_count > MAX_FILES {
                return Err(invalid("too many files"));
            }
            for (name, text) in env_files {
                let value = json(text)?;
                if !filename(name)
                    || !json_files.contains(name)
                    || !selected.contains(name)
                    || (!value.is_object() && !value.is_array())
                {
                    return Err(invalid("invalid compiled environment file"));
                }
            }
        }
    }
    Ok(DecodedStack(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::current_dir().unwrap().join(format!(
                ".compiled-stack-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn bundle(&self, name: &str, published: bool) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.join(".envoy")).unwrap();
            if published {
                fs::write(
                    path.join(".bundle"),
                    format!(r#"{{"bndlid":"gt:{name}","version":"1.0"}}"#),
                )
                .unwrap();
            }
            path
        }

        fn stack(&self, paths: &[&str]) -> PathBuf {
            let path = self.0.join("test.estack");
            let entries = paths
                .iter()
                .map(|name| format!("  - path: '{name}'\n"))
                .collect::<String>();
            fs::write(&path, format!("bundles:\n{entries}")).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn deterministic_selective_and_live() {
        let fixture = Fixture::new();
        let a = fixture.bundle("alpha", true);
        let b = fixture.bundle("beta", true);
        let live = fixture.bundle("local", false);
        fs::write(a.join(".envoy").join("commands.json"), r#"{
          "one":{"environment":["other","base.json"],"platforms":{"linux":{"architectures":{"aarch64":{"environment":["arch.json"]}}}}},
          "other":{"environment":["nested.json"]}
        }"#).unwrap();
        fs::write(
            live.join(".envoy").join("commands.json"),
            r#"{"live":{"environment":["private.json"]}}"#,
        )
        .unwrap();
        for name in [
            "global_env.json",
            "base.json",
            "nested.json",
            "arch.json",
            "private.json",
            "secret.json",
        ] {
            fs::write(
                b.join(".envoy").join(name),
                "{\n  \"Z\": \"${__BUNDLE__}\", \"A\": 1\n}",
            )
            .unwrap();
        }
        fs::write(
            b.join(".envoy").join("secret.json"),
            "secret-marker-not-json",
        )
        .unwrap();
        let path = fixture.stack(&["alpha", "local", "beta"]);
        let first = compile(&path).unwrap();
        assert_eq!(first, compile(&path).unwrap());
        assert!(!first
            .windows(b"secret-marker-not-json".len())
            .any(|part| part == b"secret-marker-not-json"));
        let data = decode(&first, &fs::read(&path).unwrap())
            .unwrap()
            .validate(&Stack::new(&path).unwrap().bundle_infos().unwrap())
            .unwrap();
        assert!(matches!(data.bundles()[1], CompiledBundle::Live));
        let CompiledBundle::Published {
            json_files,
            env_files,
            ..
        } = &data.bundles()[2]
        else {
            panic!("published");
        };
        assert_eq!(
            json_files.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "arch.json",
                "base.json",
                "global_env.json",
                "nested.json",
                "private.json",
                "secret.json"
            ]
        );
        let CompiledBundle::Published { json_files, .. } = &data.bundles()[0] else {
            panic!("published");
        };
        assert!(json_files.contains("commands.json"));
        assert_eq!(
            env_files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["arch.json", "base.json", "global_env.json", "nested.json"]
        );
        assert_eq!(
            env_files["base.json"],
            "{\n  \"Z\": \"${__BUNDLE__}\", \"A\": 1\n}"
        );
        assert_eq!(data.env_file(2, "private.json"), Some(MetadataSource::Live));
        assert_eq!(
            data.env_file(2, "missing.json"),
            Some(MetadataSource::Absent)
        );
        assert_eq!(data.env_file(1, "private.json"), Some(MetadataSource::Live));
        assert!(matches!(
            data.env_file(2, "base.json"),
            Some(MetadataSource::Compiled(_))
        ));
        assert_eq!(data.env_file(2, "../secret.json"), None);
        fs::write(b.join(".bundle"), r#"{"bndlid":"gt:beta","version":"2.0"}"#).unwrap();
        assert!(decode(&first, &fs::read(&path).unwrap())
            .unwrap()
            .validate(&Stack::new(&path).unwrap().bundle_infos().unwrap())
            .is_err());
    }

    #[test]
    fn rejects_corruption_mismatch_and_size() {
        let fixture = Fixture::new();
        fixture.bundle("alpha", true);
        let path = fixture.stack(&["alpha"]);
        let source = fs::read(&path).unwrap();
        let original = compile(&path).unwrap();
        assert!(decode(&original, b"another stack").is_err());
        let mut damaged = original.clone();
        damaged[MAGIC.len()] ^= 1;
        assert!(decode(&damaged, &source).is_err());
        assert!(decode(&original[..original.len() - 1], &source).is_err());
        assert!(decode(&vec![0; MAX_SIDECAR_SIZE + 1], &source).is_err());
        assert!(decode(b"not a sidecar", &source).is_err());
        let mut old = original;
        old[MAGIC.len() - 1] = 2;
        assert!(decode(&old, &source).is_err());
    }

    #[test]
    fn refuses_case_variant_command_files_on_every_platform() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        let stack = fixture.stack(&["alpha"]);
        for name in ["Commands.json", "commands.JSON", "COMMANDS.Json"] {
            let path = bundle.join(".envoy").join(name);
            fs::write(&path, r#"{"run":{"environment":[]}}"#).unwrap();
            let error = compile(&stack).expect_err("case variant must not be compiled");
            assert!(error.to_string().contains("noncanonical commands filename"));
            fs::remove_file(path).unwrap();
        }
        fs::write(bundle.join(".envoy").join("commands.json"), "{}").unwrap();
        compile(&stack).expect("canonical commands filename is supported");
    }

    #[test]
    fn compiles_ordered_pair_array_environment_files() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        fs::write(
            bundle.join(".envoy").join("global_env.json"),
            r#"[["VALUE","one"],["+=VALUE","two"]]"#,
        )
        .unwrap();
        let path = fixture.stack(&["alpha"]);
        let bytes = compile(&path).unwrap();
        let data = decode(&bytes, &fs::read(&path).unwrap())
            .unwrap()
            .validate(&Stack::new(&path).unwrap().bundle_infos().unwrap())
            .unwrap();
        assert!(matches!(
            data.env_file(0, "global_env.json"),
            Some(MetadataSource::Compiled(_))
        ));
    }

    #[test]
    fn compiles_existing_multisegment_published_identity_without_rewriting_it() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        fs::write(
            bundle.join(".bundle"),
            r#"{"bndlid":"gt:ext:python","version":"1.0"}"#,
        )
        .unwrap();
        fs::write(
            bundle.join(".envoy").join("commands.json"),
            r#"{"run":{"environment":[]}}"#,
        )
        .unwrap();
        let path = fixture.stack(&["alpha"]);
        let bytes = compile(&path).expect("legacy identity compiles");
        fs::write(path.with_extension("estackc"), &bytes).unwrap();
        let infos = Stack::new(&path).unwrap().bundle_infos().unwrap();
        assert_eq!(infos[0].bndlid(), "gt:ext:python");
        let compiled = decode(&bytes, &fs::read(path).unwrap())
            .unwrap()
            .validate(&infos)
            .unwrap();
        assert!(matches!(
            &compiled.bundles()[0],
            CompiledBundle::Published { bndlid, .. } if bndlid == "gt:ext:python"
        ));
        fs::remove_file(bundle.join(".envoy").join("commands.json")).unwrap();
        let mut registry = crate::commands::CommandRegistry::empty();
        registry.load_from_bundles(&infos);
        assert!(registry.get("run").is_some());
        assert!(!valid_compiled_bndlid("gt:ext::python"));
        assert!(!valid_compiled_bndlid("gt:ext:../python"));
    }

    #[test]
    fn rejects_mutable_dev_metadata_in_compilation_and_existing_sidecars() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        let path = fixture.stack(&["alpha"]);
        let source = fs::read(&path).unwrap();
        let mut old = decode(&compile(&path).unwrap(), &source).unwrap().0;
        let CompiledBundle::Published { version, .. } = &mut old.bundles[0] else {
            panic!("published");
        };
        *version = "dev".into();
        assert!(decode(&encode(&old).unwrap(), &source).is_err());
        fs::write(
            bundle.join(".bundle"),
            r#"{"bndlid":"gt:alpha","version":"dev"}"#,
        )
        .unwrap();
        let error = compile(&path).unwrap_err().to_string();
        assert!(
            error.contains("mutable") && error.contains("--no-compile"),
            "{error}"
        );
        fs::write(bundle.join(".bundle"), r#"{"version":"dev"}"#).unwrap();
        let error = compile(&path).unwrap_err().to_string();
        assert!(
            error.contains("mutable") && error.contains("--no-compile"),
            "{error}"
        );
    }

    #[test]
    fn refuses_unsafe_dependencies_and_bad_markers() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        let path = fixture.stack(&["alpha"]);
        let commands = bundle.join(".envoy").join("commands.json");
        fs::write(&commands, r#"{"x":{"environment":["../secret.json"]}}"#).unwrap();
        assert!(compile(&path).is_err());
        fs::write(&commands, r#"{"x":{"environment":["config.txt"]}}"#).unwrap();
        assert!(compile(&path).is_err());
        fs::write(&commands, r#"{"x":{"environment":[]}}"#).unwrap();
        fs::write(bundle.join(".bundle"), r#"{"version":"1.0"}"#).unwrap();
        assert!(compile(&path).is_err());
        fs::remove_file(bundle.join(".bundle")).unwrap();
        assert!(matches!(
            decode(&compile(&path).unwrap(), &fs::read(&path).unwrap())
                .unwrap()
                .validate(&Stack::new(&path).unwrap().bundle_infos().unwrap())
                .unwrap()
                .bundles()[0],
            CompiledBundle::Live
        ));
    }

    #[test]
    fn refuses_payload_with_unreferenced_file() {
        let fixture = Fixture::new();
        fixture.bundle("alpha", true);
        let path = fixture.stack(&["alpha"]);
        let source = fs::read(&path).unwrap();
        let mut data = decode(&compile(&path).unwrap(), &source).unwrap().0;
        let CompiledBundle::Published { env_files, .. } = &mut data.bundles[0] else {
            panic!("published");
        };
        env_files.insert("secret.json".to_string(), "{}".to_string());
        assert!(decode(&encode(&data).unwrap(), &source).is_err());
    }

    #[test]
    fn refuses_inconsistent_or_unsafe_inventory() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        fs::write(bundle.join(".envoy").join("global_env.json"), "{}").unwrap();
        let path = fixture.stack(&["alpha"]);
        let source = fs::read(&path).unwrap();
        let original = decode(&compile(&path).unwrap(), &source).unwrap().0;
        let mut missing = original.clone();
        let CompiledBundle::Published { json_files, .. } = &mut missing.bundles[0] else {
            panic!("published");
        };
        json_files.remove("global_env.json");
        assert!(decode(&encode(&missing).unwrap(), &source).is_err());
        let mut unsafe_name = original;
        let CompiledBundle::Published { json_files, .. } = &mut unsafe_name.bundles[0] else {
            panic!("published");
        };
        json_files.insert("../secret.json".to_string());
        assert!(decode(&encode(&unsafe_name).unwrap(), &source).is_err());

        let mut alias = decode(&compile(&path).unwrap(), &source).unwrap().0;
        let CompiledBundle::Published { json_files, .. } = &mut alias.bundles[0] else {
            panic!("published");
        };
        json_files.insert("Commands.json".to_string());
        assert!(decode(&encode(&alias).unwrap(), &source).is_err());
    }

    #[test]
    fn validates_final_roots_after_overrides_and_relocation() {
        let fixture = Fixture::new();
        fixture.bundle("alpha", true);
        let path = fixture.stack(&["alpha"]);
        let source = fs::read(&path).unwrap();
        let bytes = compile(&path).unwrap();
        let other = fixture.bundle("other", false);
        let overridden = BundleInfo::new(other.clone(), "alpha".into(), "gt".into());
        assert!(decode(&bytes, &source)
            .unwrap()
            .validate(std::slice::from_ref(&overridden))
            .is_err());
        fs::write(
            other.join(".bundle"),
            r#"{"bndlid":"gt:alpha","version":"2.0"}"#,
        )
        .unwrap();
        assert!(decode(&bytes, &source)
            .unwrap()
            .validate(std::slice::from_ref(&overridden))
            .is_err());
        fs::write(
            other.join(".bundle"),
            r#"{"bndlid":"gt:other","version":"1.0"}"#,
        )
        .unwrap();
        assert!(decode(&bytes, &source)
            .unwrap()
            .validate(std::slice::from_ref(&overridden))
            .is_err());
        fs::write(
            other.join(".bundle"),
            r#"{"bndlid":"gt:alpha","version":"1.0"}"#,
        )
        .unwrap();
        assert!(decode(&bytes, &source)
            .unwrap()
            .validate(&[overridden])
            .is_ok());
    }

    #[test]
    fn refuses_oversized_source_file() {
        let fixture = Fixture::new();
        let bundle = fixture.bundle("alpha", true);
        fs::write(
            bundle.join(".envoy").join("global_env.json"),
            vec![b' '; MAX_SIDECAR_SIZE + 1],
        )
        .unwrap();
        assert!(compile(&fixture.stack(&["alpha"])).is_err());
    }
}
