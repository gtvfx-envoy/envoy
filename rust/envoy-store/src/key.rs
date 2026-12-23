use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};

use crate::error::{Result, StoreError};

const MAX_COMPONENT_LENGTH: usize = 64;

/// Identity of one cached bundle: its colon-separated ID and version.
///
/// Numeric versions are canonicalized with a leading `v`. Every ID segment
/// becomes a directory name and must be valid on the current platform.
#[derive(Clone, Debug)]
pub struct EntryKey {
    namespace: String,
    name: String,
    version: String,
    cache_version: String,
}

impl PartialEq for EntryKey {
    fn eq(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && self.name == other.name
            && self.cache_version == other.cache_version
    }
}

impl Eq for EntryKey {}

impl Hash for EntryKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.namespace.hash(state);
        self.name.hash(state);
        self.cache_version.hash(state);
    }
}

impl EntryKey {
    /// Validate and build a key.
    pub fn new(namespace: &str, name: &str, version: &str) -> Result<Self> {
        check("namespace", namespace, MAX_COMPONENT_LENGTH, |c| {
            c.is_ascii_alphanumeric() || c == '_' || c == '-'
        })?;
        for component in name.split(':') {
            check("name", component, MAX_COMPONENT_LENGTH, |c| {
                c.is_ascii_alphanumeric() || c == '_' || c == '-'
            })?;
        }
        let version_limit = MAX_COMPONENT_LENGTH
            + usize::from(
                version.starts_with('v')
                    && version.as_bytes().get(1).is_some_and(u8::is_ascii_digit),
            );
        check("version", version, version_limit, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')
        })?;
        if version.chars().all(|c| c == '.') {
            return Err(StoreError::InvalidKey {
                part: "version",
                value: version.to_string(),
                reason: "must not be made only of dots",
            });
        }
        if version.eq_ignore_ascii_case(".store") {
            return Err(StoreError::InvalidKey {
                part: "version",
                value: version.to_string(),
                reason: "is reserved for store metadata",
            });
        }

        let cache_version = if version.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            format!("v{version}")
        } else {
            version.to_string()
        };
        Ok(Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            version: version.to_string(),
            cache_version,
        })
    }

    /// Return the namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Return the bundle name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the exact version string.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Return the entry's directory relative to the store root.
    pub(crate) fn relative_dir(&self) -> PathBuf {
        let mut path = PathBuf::from("bundles").join(&self.namespace);
        path.extend(self.name.split(':'));
        path.join(&self.cache_version)
    }

    /// Return the file name of this entry's lock.
    ///
    /// `~` cannot appear in any part, so two keys never share a lock name.
    pub(crate) fn lock_file_name(&self) -> PathBuf {
        self.auxiliary_path("lock")
    }

    /// Return the file name of this entry's refusal record.
    pub(crate) fn refusal_file_name(&self) -> PathBuf {
        self.auxiliary_path("json")
    }

    fn auxiliary_path(&self, extension: &str) -> PathBuf {
        if !self.name.contains(':') {
            return PathBuf::from(format!(
                "{}~{}~{}.{}",
                self.namespace, self.name, self.cache_version, extension
            ));
        }
        let mut path = PathBuf::from(".multi").join(&self.namespace);
        path.extend(self.name.split(':'));
        path.join(format!("{}.{}", self.cache_version, extension))
    }

    /// Rebuild a key from the name of its refusal record.
    pub(crate) fn from_refusal_file_name(file_name: &str) -> Option<Self> {
        let stem = file_name.strip_suffix(".json")?;
        let mut parts = stem.splitn(3, '~');
        let (namespace, name, version) = (parts.next()?, parts.next()?, parts.next()?);
        Self::new(namespace, name, version).ok()
    }

    pub(crate) fn from_refusal_path(path: &Path) -> Option<Self> {
        let parts = path
            .components()
            .map(|part| match part {
                Component::Normal(value) => value.to_str(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if parts.len() == 1 {
            return Self::from_refusal_file_name(parts[0]);
        }
        if parts.len() < 5 || parts[0] != ".multi" {
            return None;
        }
        let version = parts.last()?.strip_suffix(".json")?;
        let name = parts[2..parts.len() - 1].join(":");
        Self::new(parts[1], &name, version).ok()
    }
}

impl fmt::Display for EntryKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}@{}",
            self.namespace, self.name, self.version
        )
    }
}

fn check(
    part: &'static str,
    value: &str,
    max_length: usize,
    allowed: impl Fn(char) -> bool,
) -> Result<()> {
    let reason = if value.is_empty() {
        Some("must not be empty")
    } else if value.len() > max_length {
        Some("is too long")
    } else if !value.chars().all(allowed) {
        Some("contains a character that is not allowed in a store path")
    } else if cfg!(windows) && value.ends_with('.') {
        Some("must not end in a dot on Windows")
    } else if reserved_device_name(value) {
        Some("is a reserved Windows device name")
    } else {
        None
    };

    match reason {
        Some(reason) => Err(StoreError::InvalidKey {
            part,
            value: value.to_string(),
            reason,
        }),
        None => Ok(()),
    }
}

#[cfg(windows)]
fn reserved_device_name(value: &str) -> bool {
    let stem = value.split('.').next().unwrap_or(value);
    if ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
    {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (stem[..3].eq_ignore_ascii_case("COM") || stem[..3].eq_ignore_ascii_case("LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

#[cfg(not(windows))]
fn reserved_device_name(_value: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::EntryKey;
    use std::path::PathBuf;

    #[test]
    fn hierarchical_names_and_numeric_version_aliases_use_direct_paths() {
        let shorthand = EntryKey::new("envoy", "ext:python", "3.11.9-envoy.2").unwrap();
        let prefixed = EntryKey::new("envoy", "ext:python", "v3.11.9-envoy.2").unwrap();
        assert_eq!(shorthand, prefixed);
        assert_eq!(
            shorthand.relative_dir(),
            PathBuf::from("bundles")
                .join("envoy")
                .join("ext")
                .join("python")
                .join("v3.11.9-envoy.2")
        );
        assert!(EntryKey::new("envoy", "one:two:three:four", "dev").is_ok());
        assert!(EntryKey::new("envoy", "one::two", "dev").is_err());
    }

    #[test]
    fn normalizes_numeric_version_aliases() {
        let with_prefix = EntryKey::new("gt", "envoy", "v0.7.0").unwrap();
        let without = EntryKey::new("gt", "envoy", "0.7.0").unwrap();

        assert_eq!(with_prefix, without);
        assert_eq!(with_prefix.to_string(), "gt:envoy@v0.7.0");
    }

    #[test]
    fn maximum_length_numeric_versions_and_their_prefixed_aliases_are_valid() {
        let version = "1".repeat(64);
        let prefixed = format!("v{version}");
        assert_eq!(
            EntryKey::new("gt", "tool", &version).unwrap(),
            EntryKey::new("gt", "tool", &prefixed).unwrap()
        );
        assert!(EntryKey::new("gt", "tool", &format!("{version}1")).is_err());
        assert!(EntryKey::new("gt", "tool", &format!("{prefixed}1")).is_err());
    }

    #[test]
    fn accepts_revision_and_build_versions() {
        assert!(EntryKey::new("ext", "python", "3.11.9-envoy.2").is_ok());
        assert!(EntryKey::new("ext", "pyside", "6.11.1-envoy.1+build.5").is_ok());
    }

    #[test]
    fn rejects_parts_that_are_not_safe_path_components() {
        for (namespace, name, version) in [
            ("gt", "envoy", ""),
            ("gt", "envoy", ".."),
            ("gt", "envoy", ".store"),
            ("gt", "envoy", ".STORE"),
            ("gt", "envoy", "1.0/../x"),
            ("gt", "envoy", r"1.0\0"),
            ("gt", "en voy", "1.0.0"),
            ("g:t", "envoy", "1.0.0"),
            ("gt", "", "1.0.0"),
            ("", "envoy", "1.0.0"),
        ] {
            assert!(
                EntryKey::new(namespace, name, version).is_err(),
                "{namespace}:{name}@{version} should be rejected"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_reserved_device_components() {
        for value in ["CON", "nul", "Aux", "COM1", "lpt9"] {
            assert!(EntryKey::new("envoy", value, "dev").is_err(), "{value}");
            assert!(EntryKey::new(value, "tool", "dev").is_err(), "{value}");
        }
        for version in ["CON", "nul.txt", "LPT1.foo", "1.0."] {
            assert!(
                EntryKey::new("envoy", "tool", version).is_err(),
                "{version}"
            );
        }
        for value in ["CONSOLE", "COM0", "COM10", "NUL0"] {
            assert!(EntryKey::new("envoy", value, "dev").is_ok(), "{value}");
        }
    }

    #[test]
    fn lock_names_are_distinct_for_distinct_keys() {
        let first = EntryKey::new("a_", "b", "1").unwrap();
        let second = EntryKey::new("a", "_b", "1").unwrap();

        assert_ne!(first.lock_file_name(), second.lock_file_name());
    }
}
