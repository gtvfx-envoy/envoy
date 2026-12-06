//! Handing over to the envoy app.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use crate::error::EXIT_SOFTWARE;

/// Names the exact executable that is running, so a nested `envoy` call stays
/// on the same version as the one that started it.
pub const BIN_LOCK_VAR: &str = "ENVOY_BIN_LOCK";

/// Names the launcher itself, so something inside the app can start it again.
pub const BIN_FLOAT_VAR: &str = "ENVOY_BIN_FLOAT";

/// Run `exe` with `args` exactly as given, and return its exit code.
///
/// `float` is recorded for the app unless the environment already names a
/// launcher, so a nested call keeps pointing at the outermost one.
pub fn launch(exe: &Path, args: &[OsString], float: Option<&Path>) -> i32 {
    let mut command = Command::new(exe);
    command.args(args).env(BIN_LOCK_VAR, exe);
    if let Some(float) = float {
        if std::env::var_os(BIN_FLOAT_VAR).is_none_or(|existing| existing.is_empty()) {
            command.env(BIN_FLOAT_VAR, float);
        }
    }
    hand_over(command, exe)
}

/// On Unix the shim becomes the app, so signals, the terminal and the exit
/// code are the app's own and the shim costs nothing while it runs.
#[cfg(unix)]
fn hand_over(mut command: Command, exe: &Path) -> i32 {
    use std::os::unix::process::CommandExt;

    let error = command.exec();
    eprintln!("envoy: cannot run {}: {error}", exe.display());
    EXIT_SOFTWARE
}

/// Windows cannot replace a process, so the shim waits for the app and passes
/// its exit code on. Ctrl+C reaches both on a shared console; the shim ignores
/// it so the app decides what to do and its exit code is not lost.
#[cfg(not(unix))]
fn hand_over(mut command: Command, exe: &Path) -> i32 {
    let _ = ctrlc::set_handler(|| {});

    match command.status() {
        Ok(status) => status.code().unwrap_or(EXIT_SOFTWARE),
        Err(error) => {
            eprintln!("envoy: cannot run {}: {error}", exe.display());
            #[cfg(windows)]
            if is_scanner_error(error.raw_os_error()) {
                let path = exe.to_path_buf();
                let hash =
                    crate::source::within(std::time::Duration::from_millis(500), move || {
                        sha256(&path)
                    });
                eprintln!("{}", scanner_hint(hash.as_ref().map(String::as_str)));
            }
            EXIT_SOFTWARE
        }
    }
}

#[cfg(any(windows, test))]
fn is_scanner_error(code: Option<i32>) -> bool {
    matches!(code, Some(225 | 226))
}

#[cfg(any(windows, test))]
fn scanner_hint(hash: Result<&str, &std::io::Error>) -> String {
    let hash_line = match hash {
        Ok(hash) => format!("envoy: SHA-256: {hash}"),
        Err(error) => format!("envoy: SHA-256 unavailable: {error}"),
    };
    format!(
        "envoy: Windows reported that antivirus software blocked this file.\n\
         {hash_line}\n\
         envoy: Check Windows Security > Virus & threat protection > Protection history, \
         and contact your administrator. Verify the file before restoring it."
    )
}

#[cfg(windows)]
fn sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    use sha2::{Digest, Sha256};

    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_scanner_errors_get_the_antivirus_hint() {
        assert!(is_scanner_error(Some(225)));
        assert!(is_scanner_error(Some(226)));
        assert!(!is_scanner_error(Some(2)));
        assert!(!is_scanner_error(None));

        let hint = scanner_hint(Ok("1234"));
        assert!(hint.contains("SHA-256: 1234"));
        assert!(hint.contains("Protection history"));
        assert!(hint.contains("Verify the file"));
        let error = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        assert!(scanner_hint(Err(&error)).contains("SHA-256 unavailable: timed out"));
    }

    #[cfg(windows)]
    #[test]
    fn scanner_codes_and_file_hashes_on_windows() {
        for code in [225, 226] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(is_scanner_error(error.raw_os_error()));
        }
        let dir = tempfile::tempdir().expect("temporary directory");
        let file = dir.path().join("sample");
        std::fs::write(&file, b"abc").expect("write sample");
        assert_eq!(
            sha256(&file).expect("hash sample"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(sha256(&dir.path().join("missing")).is_err());
    }
}
