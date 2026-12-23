use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::fill;

#[cfg(unix)]
fn validate_link(
    source: &Path,
    canonical_source: &Path,
    link: &fill::PlannedLink,
) -> io::Result<()> {
    use std::path::Component;

    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "development Bundle link {} must stay within its source",
                link.relative.display()
            ),
        )
    };
    let parent = link.relative.parent().unwrap_or_else(|| Path::new(""));
    let mut depth = parent.components().count();
    let excluded = canonical_source.join(crate::state::STATE_DIR);
    let mut prefix = source.join(parent);
    for component in link.target.components() {
        match component {
            Component::Normal(name) => {
                if name == crate::state::STATE_DIR
                    && fs::canonicalize(&prefix).is_ok_and(|parent| parent == canonical_source)
                {
                    return Err(invalid());
                }
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => depth = depth.checked_sub(1).ok_or_else(invalid)?,
            Component::RootDir | Component::Prefix(_) => return Err(invalid()),
        }
        prefix.push(component.as_os_str());
        let mut existing = prefix.clone();
        loop {
            match fs::canonicalize(&existing) {
                Ok(resolved) => {
                    if !resolved.starts_with(canonical_source) || resolved.starts_with(&excluded) {
                        return Err(invalid());
                    }
                    let suffix = prefix.strip_prefix(&existing).map_err(|_| invalid())?;
                    if resolved.join(suffix).starts_with(&excluded) {
                        return Err(invalid());
                    }
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound && existing.pop() => {}
                Err(error) => return Err(error),
            }
        }
    }

    let mut candidate = source.join(parent).join(&link.target);
    loop {
        match fs::canonicalize(&candidate) {
            Ok(resolved) => {
                return if resolved.starts_with(canonical_source) {
                    Ok(())
                } else {
                    Err(invalid())
                };
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if link
                    .target
                    .components()
                    .any(|part| part == Component::ParentDir)
                {
                    return Err(invalid());
                }
                if !candidate.pop() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn bytes(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

#[cfg(unix)]
fn path(hash: &mut Sha256, value: &Path) {
    use std::os::unix::ffi::OsStrExt;
    bytes(hash, value.as_os_str().as_bytes());
}

#[cfg(windows)]
fn path(hash: &mut Sha256, value: &Path) {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u8> = value
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    bytes(hash, &wide);
}

#[cfg(unix)]
fn permissions(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(windows)]
fn permissions(metadata: &fs::Metadata) -> u32 {
    u32::from(metadata.permissions().readonly())
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct SourceStamp {
    directories: Vec<(PathBuf, SystemTime, u32)>,
    files: Vec<(PathBuf, u64, SystemTime, u32)>,
    links: Vec<(PathBuf, PathBuf)>,
}

pub(crate) fn source_stamp(source: &Path) -> io::Result<SourceStamp> {
    let plan = fill::plan(source)?;
    let mut directories = Vec::with_capacity(plan.directories.len() + 1);
    for path in std::iter::once(Path::new("")).chain(plan.directories.iter().map(PathBuf::as_path))
    {
        let metadata = fs::metadata(source.join(path))?;
        directories.push((
            path.to_path_buf(),
            metadata.modified()?,
            permissions(&metadata),
        ));
    }
    let mut files = Vec::with_capacity(plan.files.len());
    for entry in plan.files {
        let path = source.join(&entry.relative);
        let metadata = fs::metadata(&path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "development Bundle entry is not a regular file: {}",
                    path.display()
                ),
            ));
        }
        files.push((
            entry.relative,
            metadata.len(),
            metadata.modified()?,
            permissions(&metadata),
        ));
    }
    let mut links: Vec<_> = plan
        .links
        .into_iter()
        .map(|link| (link.relative, link.target))
        .collect();
    directories.sort();
    files.sort();
    links.sort();
    Ok(SourceStamp {
        directories,
        files,
        links,
    })
}

pub(crate) fn fingerprint(source: &Path) -> io::Result<Vec<u8>> {
    let mut plan = fill::plan(source)?;
    plan.directories.sort();
    plan.files.sort_by(|a, b| a.relative.cmp(&b.relative));
    plan.links.sort_by(|a, b| a.relative.cmp(&b.relative));
    #[cfg(unix)]
    let canonical_source = if plan.links.is_empty() {
        None
    } else {
        Some(fs::canonicalize(source)?)
    };
    let mut hash = Sha256::new();
    #[cfg(unix)]
    hash.update((permissions(&fs::metadata(source)?) | 0o200).to_le_bytes());
    for directory in &plan.directories {
        hash.update(b"d");
        path(&mut hash, directory);
        #[cfg(unix)]
        hash.update(permissions(&fs::metadata(source.join(directory))?).to_le_bytes());
    }
    for link in &plan.links {
        #[cfg(unix)]
        validate_link(
            source,
            canonical_source.as_deref().expect("link source"),
            link,
        )?;
        hash.update(b"l");
        path(&mut hash, &link.relative);
        path(&mut hash, &link.target);
    }
    let mut buffer = [0_u8; 64 * 1024];
    for entry in &plan.files {
        hash.update(b"f");
        path(&mut hash, &entry.relative);
        let file_path = source.join(&entry.relative);
        let metadata = fs::metadata(&file_path)?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "development Bundle entry is not a regular file: {}",
                    file_path.display()
                ),
            ));
        }
        hash.update(permissions(&metadata).to_le_bytes());
        hash.update(entry.size.to_le_bytes());
        let mut file = File::open(file_path)?;
        let mut read = 0_u64;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            read += count as u64;
            hash.update(&buffer[..count]);
        }
        if read != entry.size {
            return Err(io::Error::other(
                "development source changed during fingerprinting",
            ));
        }
    }
    Ok(hash.finalize().to_vec())
}
