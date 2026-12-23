use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use assert_cmd::Command;
use envoy_core::bundle_cache::BundleCache;
use envoy_core::user_config::UserConfig;

#[path = "../../test_support/startable.rs"]
mod startable;

fn stdout_text(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr_text(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(prefix: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!("{prefix}_{unique}_{}", std::process::id()));
        fs::create_dir_all(&path).expect("scratch dir should be created");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn base_command() -> Command {
    isolated(Command::cargo_bin("envoy").expect("envoy binary should build"))
}

/// `command` with every setting that could leak in from the machine running the
/// tests taken away.
fn isolated(mut command: Command) -> Command {
    command
        .env_remove("ENVOY_BNDL_ROOTS")
        .env_remove("ENVOY_STACK")
        .env_remove("ENVOY_STACK_CONTEXT")
        .env_remove("ENVOY_STACK_ROOTS")
        .env_remove("ENVOY_CONFIG_ROOT")
        .env_remove("ENVOY_COMMANDS_FILE")
        .env_remove("ENVOY_ALLOWLIST")
        .env_remove("ENVOY_PYTHON_API")
        .env_remove("ENVOY_OWN_BIN")
        .env_remove("ENVOY_TELEMETRY_ENABLED")
        .env_remove("ENVOY_TELEMETRY_ENDPOINT")
        .env_remove("ENVOY_TELEMETRY_REDACT_ARGS")
        .env_remove("ENVOY_CACHE_ROOT")
        .env_remove("ENVOY_CACHE_MAX_IDLE_DAYS")
        .env_remove("ENVOY_CACHE_MAX_SIZE")
        .env_remove("ENVOY_CACHE_MAX_PATH")
        .env_remove("ENVOY_BUNDLE_CACHE")
        .env_remove("ENVOY_DISABLE_BUNDLE_CACHE")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_EXPORTER_OTLP_TIMEOUT")
        .env_remove("OTEL_SERVICE_NAME")
        .env_remove("OTEL_RESOURCE_ATTRIBUTES")
        // Caching is off unless a test turns it on with a root of its own, so no
        // test writes to the real home directory.
        .env("ENVOY_CACHE", "off");
    command
}

fn write_stack(path: &Path, namespace: &str, bundle: &Path) {
    let bundle_path = bundle.to_string_lossy().replace('\'', "''");
    fs::write(
        path,
        format!("namespace: {namespace}\nbundles:\n  - path: '{bundle_path}'\n"),
    )
    .expect("stack should be written");
}

#[test]
fn compiled_stack_warms_only_bundles_needed_by_the_command() {
    let scratch = ScratchDir::new("envoy_compiled_stack");
    let root = scratch.path();
    let share = root.join("share");
    #[cfg(windows)]
    let alias =
        vec![env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"))];
    #[cfg(windows)]
    let child_args = ["/c", "echo", "%PROJECT%"];
    #[cfg(not(windows))]
    let alias = vec![String::from("/bin/sh")];
    #[cfg(not(windows))]
    let child_args = ["-c", "printf '%s\\n' \"$PROJECT\"", ""];
    let command = serde_json::json!({"run": {"environment": [], "alias": alias}}).to_string();
    let mut bundles = Vec::new();
    for (name, contents) in [
        ("tool", command.as_str()),
        ("settings", r#"{"PROJECT":"studio"}"#),
        ("library", r#"{"LIBRARY":"${__BUNDLE__}/lib"}"#),
        ("extra", r#"{"later":{"environment":[],"alias":["later"]}}"#),
    ] {
        let bundle = share.join(name).join("1.0.0");
        let env_dir = bundle.join(".envoy");
        fs::create_dir_all(&env_dir).expect("Bundle environment directory");
        fs::write(
            bundle.join(".bundle"),
            format!(r#"{{"bndlid":"gt:{name}","version":"1.0.0"}}"#),
        )
        .expect("Bundle marker");
        let file = if name == "tool" || name == "extra" {
            "commands.json"
        } else {
            "global_env.json"
        };
        fs::write(env_dir.join(file), contents).expect("Bundle metadata");
        bundles.push(bundle);
    }
    let stack = share.join("studio.estack");
    let entries = bundles
        .iter()
        .map(|bundle| {
            format!(
                "  - path: '{}'\n",
                bundle.display().to_string().replace('\'', "''")
            )
        })
        .collect::<String>();
    fs::write(&stack, format!("namespace: gt\nbundles:\n{entries}")).expect("Stack");
    let sidecar = envoy_core::compiled_stack::compile(&stack).expect("compile Stack");
    fs::write(stack.with_extension("estackc"), &sidecar).expect("compiled sidecar");

    let compiled_cache = root.join("compiled-cache");
    base_command()
        .arg(format!("--stack={}", stack.display()))
        .args(["--noop", "run"])
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &compiled_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert!(compiled_cache.join("bundles/gt/tool/v1.0.0").is_dir());
    assert!(compiled_cache.join("bundles/gt/library/v1.0.0").is_dir());
    assert!(!compiled_cache.join("bundles/gt/settings/v1.0.0").exists());

    let blocked_cache = root.join("blocked-snapshot-cache");
    fs::create_dir_all(&blocked_cache).expect("cache root");
    fs::write(blocked_cache.join("snapshots"), "not a directory").expect("block snapshots");
    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .args(["--noop", "run"])
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &blocked_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert!(stderr_text(&assert).contains("could not remember stack studio for offline use"));

    fs::write(stack.with_extension("estackc"), b"invalid").expect("corrupt sidecar");
    let fallback_cache = root.join("fallback-cache");
    base_command()
        .arg(format!("--stack={}", stack.display()))
        .args(["--noop", "run"])
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &fallback_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert!(fallback_cache.join("bundles/gt/settings/v1.0.0").is_dir());

    fs::write(stack.with_extension("estackc"), &sidecar).expect("restore sidecar");
    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .arg("run")
        .args(child_args)
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &compiled_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert_eq!(stdout_text(&assert).trim(), "studio");

    let disabled_cache = root.join("disabled-cache");
    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .args(["--cache", "off", "run"])
        .args(child_args)
        .env("ENVOY_CACHE_ROOT", &disabled_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert_eq!(stdout_text(&assert).trim(), "studio");
    assert!(!disabled_cache.exists());

    fs::rename(&share, root.join("offline")).expect("disconnect share");
    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .arg("run")
        .args(child_args)
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &compiled_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .success();
    assert_eq!(stdout_text(&assert).trim(), "studio");
    assert!(!compiled_cache.join("bundles/gt/settings/v1.0.0").exists());

    for args in [vec!["--noop", "run"], vec!["cache", "warm", "run"]] {
        base_command()
            .arg(format!("--stack={}", stack.display()))
            .args(args)
            .env("ENVOY_CACHE", "on")
            .env("ENVOY_CACHE_ROOT", &compiled_cache)
            .env("ENVOY_CONFIG_ROOT", root.join("config"))
            .assert()
            .success();
    }

    for args in [
        vec!["--noop", "later"],
        vec!["cache", "warm", "later"],
        vec!["--noop"],
        vec!["cache", "warm"],
    ] {
        let assert = base_command()
            .arg(format!("--stack={}", stack.display()))
            .args(&args)
            .env("ENVOY_CACHE", "on")
            .env("ENVOY_CACHE_ROOT", &compiled_cache)
            .env("ENVOY_CONFIG_ROOT", root.join("config"))
            .assert()
            .failure();
        let stdout = stdout_text(&assert);
        assert!(stdout.contains("gt:extra@1.0.0"), "{args:?}: {stdout}");
        assert!(stdout.contains("unavailable"), "{args:?}: {stdout}");
        assert!(!stdout.contains("no .bundle marker"), "{args:?}: {stdout}");
    }

    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .arg("--noop")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &fallback_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .failure();
    assert!(stdout_text(&assert).contains("gt:extra@1.0.0"));

    let assert = base_command()
        .arg(format!("--stack={}", stack.display()))
        .arg("--override-bundle")
        .arg(format!(
            "gt:tool={}",
            root.join("offline/tool/1.0.0").display()
        ))
        .arg("run")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &compiled_cache)
        .env("ENVOY_CONFIG_ROOT", root.join("config"))
        .assert()
        .failure();
    assert!(stderr_text(&assert).contains("cannot apply bundle overrides"));
}

#[test]
fn mutable_dev_publish_refreshes_cached_environment() {
    let scratch = ScratchDir::new("envoy_mutable_dev");
    let root = scratch.path();
    let dev = root.join("tool").join("dev");
    let stable = root.join("globals").join("1.0");
    for (bundle, id, version) in [(&dev, "gt:tool", "dev"), (&stable, "gt:globals", "1.0")] {
        fs::create_dir_all(bundle.join(".envoy")).unwrap();
        fs::write(
            bundle.join(".bundle"),
            format!(r#"{{"bndlid":"{id}","version":"{version}"}}"#),
        )
        .unwrap();
    }
    #[cfg(windows)]
    let alias =
        env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"));
    #[cfg(not(windows))]
    let alias = String::from("/bin/sh");
    #[cfg(windows)]
    let args = ["/c", "echo", "%PROJECT%"];
    #[cfg(not(windows))]
    let args = ["-c", "printf '%s\\n' \"$PROJECT\"", ""];
    fs::write(
        dev.join(".envoy").join("commands.json"),
        serde_json::json!({"run": {"environment": [], "alias": [alias]}}).to_string(),
    )
    .unwrap();
    fs::write(
        stable.join(".envoy").join("global_env.json"),
        r#"{"STABLE":"yes"}"#,
    )
    .unwrap();
    let global = dev.join(".envoy").join("global_env.json");
    let stack = root.join("studio.estack");
    let paths = [&dev, &stable]
        .iter()
        .map(|path| {
            format!(
                "  - path: '{}'\n",
                path.display().to_string().replace('\'', "''")
            )
        })
        .collect::<String>();
    fs::write(&stack, format!("bundles:\n{paths}")).unwrap();
    for expected in ["old", "new"] {
        fs::write(&global, format!(r#"{{"PROJECT":"{expected}"}}"#)).unwrap();
        let assert = base_command()
            .arg(format!("--stack={}", stack.display()))
            .arg("run")
            .args(args)
            .env("ENVOY_CACHE", "on")
            .env("ENVOY_CACHE_ROOT", root.join("cache"))
            .env("ENVOY_CONFIG_ROOT", root.join("config"))
            .assert()
            .success();
        assert_eq!(stdout_text(&assert).trim(), expected);
    }
    assert!(root.join("cache/bundles/gt/globals/v1.0").is_dir());
    assert!(root.join("cache/bundles/gt/tool/dev").is_dir());
}

#[test]
fn cache_upgrade_requires_quiescence_confirmation_and_preserves_old_entries() {
    let scratch = ScratchDir::new("envoy_cache_upgrade");
    let root = scratch.path();
    let cache = root.join("cache");
    let old = cache.join("bundles").join("gt").join("tool").join("1.0");
    fs::create_dir_all(old.join(".store")).unwrap();
    fs::write(
        cache.join("store.json"),
        r#"{"format":1,"created_by":"old"}"#,
    )
    .unwrap();
    fs::write(
        old.join(".store").join("state.json"),
        r#"{"format":1,"complete":true,"bytes":3,"files":1,"source":"old","filled_at":0,"created_by":"old"}"#,
    )
    .unwrap();
    fs::write(old.join("tool.txt"), "old").unwrap();

    let status = base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "status"])
        .assert()
        .failure();
    assert!(stderr_text(&status).contains("upgrade"));
    base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "upgrade"])
        .assert()
        .failure();
    assert!(old.is_dir());
    base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "upgrade", "--confirm-quiescent"])
        .assert()
        .success();
    let new = cache.join("bundles").join("gt").join("tool").join("v1.0");
    assert_eq!(fs::read_to_string(new.join("tool.txt")).unwrap(), "old");
    assert!(!old.exists());
}

#[test]
fn cache_commands_explain_how_to_recover_a_missing_or_invalid_marker() {
    for corrupt in [false, true] {
        let scratch = ScratchDir::new("envoy_cache_bad_marker");
        let cache = scratch.path().join("cache");
        let entry = cache.join("bundles").join("gt").join("tool").join("v1");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("keep.txt"), "preserve").unwrap();
        if corrupt {
            fs::write(cache.join("store.json"), "{").unwrap();
        }
        for action in [
            vec!["cache", "status"],
            vec!["cache", "clear"],
            vec!["cache", "upgrade", "--confirm-quiescent"],
        ] {
            let result = base_command()
                .arg("--cache-root")
                .arg(&cache)
                .args(action)
                .assert()
                .failure();
            let error = stderr_text(&result);
            assert!(error.contains("restore"), "{error}");
            assert!(error.contains("move the cache directory aside"), "{error}");
            assert_eq!(
                fs::read_to_string(entry.join("keep.txt")).unwrap(),
                "preserve"
            );
        }
    }
}

#[test]
fn cache_clear_reports_damaged_identity_without_claiming_it_is_in_use() {
    let scratch = ScratchDir::new("envoy_cache_bad_identity");
    let (stack, _, _) = published_studio(&scratch);
    let cache = scratch.path().join("cache");
    base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("--noop")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &cache)
        .assert()
        .success();
    let entry = cache.join("bundles").join("gt").join("tool").join("v1.0.0");
    fs::write(entry.join(".store").join("key.json"), "invalid").unwrap();

    let result = base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "clear"])
        .assert()
        .failure();
    assert!(stderr_text(&result).contains("Could not safely remove"));
    assert!(!stdout_text(&result).contains("something is using"));
    assert!(entry.exists());
}

/// All JSON files dropped under `dir`, sorted by filename (chronological,
/// since telemetry file-drop names are timestamp-prefixed).
fn telemetry_files_in(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths
}

#[test]
fn help_lists_expected_flags() {
    let assert = base_command().arg("--help").assert().success();
    let stdout = stdout_text(&assert);

    for expected in [
        "--list",
        "--info <COMMAND>",
        "--which <COMMAND>",
        "--commands-file <PATH>",
        "--stack <NAME_OR_PATH>",
        "--set-stack <NAME_OR_PATH>",
        "--get-stack",
        "--list-stacks",
        "--override-bundle <BNDLID=PATH>",
        "--set-config <KEY=VALUE>",
        "--get-config [<KEY>]",
        "--list-configs",
        "--ignore-config",
        "--env <ENV_COMMAND>",
        "--tag <TAG>",
        "--incognito",
        "--shell",
        "--trace <VAR>",
        "-cf",
        "-s",
        "-o",
    ] {
        assert!(
            stdout.contains(expected),
            "expected help to mention {expected}, got:\n{stdout}"
        );
    }
}

#[test]
fn legacy_bundles_config_flag_is_rejected() {
    let assert = base_command()
        .args(["--bundles-config", "legacy.json"])
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("unexpected argument '--bundles-config'"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn version_prints_a_version_string() {
    let assert = base_command().arg("--version").assert().success();
    let stdout = stdout_text(&assert);

    assert!(stdout.starts_with("envoy "), "stdout was:\n{stdout}");
}

#[test]
fn list_configs_runs_without_error() {
    let scratch = ScratchDir::new("envoy_list_configs");

    base_command()
        .arg("--list-configs")
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
}

#[test]
fn set_config_and_get_config_round_trip() {
    let scratch = ScratchDir::new("envoy_user_config");
    let config_path = scratch.path().join("user_config.json");

    let set_assert = base_command()
        .args(["--set-config", "verbosity=verbose"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    let set_stdout = stdout_text(&set_assert);
    assert!(set_stdout.contains("Saved: verbosity = \"verbose\""));

    let get_assert = base_command()
        .args(["--get-config", "verbosity"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    let get_stdout = stdout_text(&get_assert);
    assert!(get_stdout.contains("verbosity = \"verbose\""));
    assert!(config_path.is_file());
}

#[test]
fn stack_config_can_be_set_read_and_cleared_through_cli() {
    let scratch = ScratchDir::new("envoy_stack_config");
    let stack_path = scratch.path().join("studio.estack");
    let stack_value = stack_path.to_string_lossy();

    base_command()
        .args(["--set-config", &format!("stack={stack_value}")])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();

    let get_assert = base_command()
        .args(["--get-config", "stack"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    assert!(stdout_text(&get_assert).contains("stack ="));
    let persisted_config = UserConfig::load(Some(scratch.path().join("user_config.json")));
    assert_eq!(persisted_config.get("stack"), Some(stack_value.as_ref()));

    base_command()
        .args(["--set-config", "stack="])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();

    let cleared_assert = base_command()
        .args(["--get-config", "stack"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    assert!(stdout_text(&cleared_assert).contains("stack: <not set>"));
}

fn write_minimal_checkout_bundle(bundle_root: &Path) {
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");
}

/// `--docs` with no bundle argument opens envoy's own docs and is not
/// covered by an integration test here (it spawns a real OS file-open
/// command) -- see `app::tests::resolve_bundle_docs_target_*` in
/// `src/app.rs` for unit coverage of the bundle-scoped resolution logic
/// without that side effect. These two cases stay integration-testable
/// because both return an error before ever reaching the OS-open call.
#[test]
fn docs_reports_bundle_not_found() {
    let scratch = ScratchDir::new("envoy_docs_bundle_missing");
    let bundle_root = scratch.path().join("gt").join("maya");
    write_minimal_checkout_bundle(&bundle_root);
    let stack_path = scratch.path().join("studio.estack");
    write_stack(&stack_path, "bfd", &bundle_root);

    let assert = base_command()
        .arg("--stack")
        .arg(&stack_path)
        .args(["--docs", "gt:does-not-exist"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);
    assert!(
        stderr.contains("Bundle 'gt:does-not-exist' not found"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn docs_reports_no_docs_found_for_a_bundle_without_docs_or_readme() {
    let scratch = ScratchDir::new("envoy_docs_no_docs");
    let bundle_root = scratch.path().join("gt").join("maya");
    write_minimal_checkout_bundle(&bundle_root);
    let stack_path = scratch.path().join("studio.estack");
    write_stack(&stack_path, "bfd", &bundle_root);

    let assert = base_command()
        .arg("--stack")
        .arg(&stack_path)
        .args(["--docs", "gt:maya"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);
    assert!(
        stderr.contains("No docs found for 'gt:maya'"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn set_stack_validates_and_persists_a_real_stack_path() {
    let scratch = ScratchDir::new("envoy_set_stack_valid");
    let bundle_root = scratch.path().join("gt").join("maya");
    write_minimal_checkout_bundle(&bundle_root);
    let stack_path = scratch.path().join("studio.estack");
    write_stack(&stack_path, "bfd", &bundle_root);
    let stack_value = stack_path.to_string_lossy();

    let set_assert = base_command()
        .args(["--set-stack", &stack_value])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    assert!(stdout_text(&set_assert).contains("Saved default stack"));

    let persisted_config = UserConfig::load(Some(scratch.path().join("user_config.json")));
    assert_eq!(persisted_config.get("stack"), Some(stack_value.as_ref()));

    let get_assert = base_command()
        .args(["--get-stack"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    let get_stdout = stdout_text(&get_assert);
    assert!(
        get_stdout.contains("Stack: studio"),
        "stdout was:\n{get_stdout}"
    );
    // `Stack::current()` reports a canonicalized path with any Windows
    // extended-length `\\?\` prefix stripped (see `resolve_input_path`/
    // `normalize_windows_path` in envoy-core), so canonicalize
    // `stack_path` the same way here too, to avoid flakiness if the raw
    // and canonicalized forms differ (e.g. a symlinked temp dir).
    let canonical_stack_path = fs::canonicalize(&stack_path)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| stack_path.display().to_string());
    let expected_path = canonical_stack_path
        .strip_prefix(r"\\?\")
        .unwrap_or(&canonical_stack_path);
    assert!(
        get_stdout.contains(expected_path),
        "stdout was:\n{get_stdout}"
    );
}

#[test]
fn set_stack_rejects_an_unresolvable_value_without_persisting() {
    let scratch = ScratchDir::new("envoy_set_stack_invalid");

    let assert = base_command()
        .args(["--set-stack", "definitely-not-a-real-stack"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);
    assert!(stderr.contains("not found"), "stderr was:\n{stderr}");

    let persisted_config = UserConfig::load(Some(scratch.path().join("user_config.json")));
    assert_eq!(persisted_config.get("stack"), None);
}

#[test]
fn get_stack_reports_none_selected_when_nothing_is_configured() {
    let scratch = ScratchDir::new("envoy_get_stack_none");

    let assert = base_command()
        .args(["--get-stack"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .assert()
        .success();
    assert!(stdout_text(&assert).contains("No stack currently selected"));
}

#[test]
fn list_stacks_reports_none_found_with_empty_stack_roots() {
    let scratch = ScratchDir::new("envoy_list_stacks_empty");

    let assert = base_command()
        .args(["--list-stacks"])
        .env("ENVOY_CONFIG_ROOT", scratch.path())
        .env("ENVOY_STACK_ROOTS", "")
        .assert()
        .success();
    assert!(stdout_text(&assert).contains("No named stacks found"));
}

#[test]
fn raw_absolute_path_executable_runs_successfully() {
    #[cfg(windows)]
    let comspec =
        env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"));
    #[cfg(windows)]
    let args = [comspec.as_str(), "/c", "exit", "0"];

    #[cfg(not(windows))]
    let args = ["/bin/sh", "-c", "exit 0"];

    base_command().args(args).assert().success();
}

#[test]
fn unregistered_command_name_returns_not_found() {
    let scratch = ScratchDir::new("envoy_missing_command");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{
  "known": {
    "environment": []
  }
}"#,
    )
    .expect("commands.json should be written");

    let assert = base_command()
        .arg("missing_command")
        .current_dir(scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("Error: Command 'missing_command' not found"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn command_info_reports_target_and_platform_resolution() {
    let scratch = ScratchDir::new("envoy_platform_info");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    let commands_text = format!(
        r#"{{
  "known": {{
    "environment": [],
    "alias": ["base-tool"],
    "platforms": {{
      "{}": {{
        "alias": ["os-tool"],
        "architectures": {{
          "{}": {{"alias": ["target-tool"]}}
        }}
      }}
    }}
  }}
}}"#,
        env::consts::OS,
        env::consts::ARCH
    );
    fs::write(envoy_dir.join("commands.json"), commands_text)
        .expect("commands.json should be written");

    let assert = base_command()
        .args(["--info", "known"])
        .current_dir(scratch.path())
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains(&format!(
            "Target: {}/{}",
            env::consts::OS,
            env::consts::ARCH
        )),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Configuration: base -> {} -> {}",
            env::consts::OS,
            env::consts::ARCH
        )),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Executable: target-tool"),
        "stdout was:\n{stdout}"
    );
}

/// Writes a published bundle whose `show` command prints the bundle root it was
/// loaded from, so a test can tell the share from the cache.
///
/// The command is a script shipped inside the bundle, which also proves that the
/// cached copy keeps it runnable.
fn write_published_tool(root: &Path, name: &str, version: &str) {
    let envoy_dir = root.join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        root.join(".bundle"),
        format!(r#"{{"bndlid": "gt:{name}", "name": "{name}", "version": "{version}"}}"#),
    )
    .expect(".bundle marker should be written");

    let script = if cfg!(windows) { "show.bat" } else { "show.sh" };
    let body = if cfg!(windows) {
        "@echo %SHOWN_ROOT%\r\n"
    } else {
        "#!/bin/sh\necho \"$SHOWN_ROOT\"\n"
    };
    fs::write(root.join(script), body).expect("script should be written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join(script), fs::Permissions::from_mode(0o755))
            .expect("script should be executable");
    }

    fs::write(
        envoy_dir.join("commands.json"),
        format!(
            r#"{{"show": {{"environment": ["show_env.json"], "alias": ["${{__BUNDLE__}}/{script}"]}}}}"#
        ),
    )
    .expect("commands.json should be written");
    fs::write(
        envoy_dir.join("show_env.json"),
        r#"{"SHOWN_ROOT": "${__BUNDLE__}"}"#,
    )
    .expect("show_env.json should be written");
}

/// Writes a published bundle that does nothing for the `show` command.
fn write_published_extra(root: &Path, name: &str, version: &str) {
    fs::create_dir_all(root.join(".envoy")).expect(".envoy dir should be created");
    fs::write(
        root.join(".bundle"),
        format!(r#"{{"bndlid": "gt:{name}", "name": "{name}", "version": "{version}"}}"#),
    )
    .expect(".bundle marker should be written");
    fs::write(root.join(".envoy").join("other_env.json"), "{}")
        .expect("other_env.json should be written");
}

fn write_stack_of(path: &Path, bundles: &[&Path]) {
    let entries: String = bundles
        .iter()
        .map(|bundle| {
            format!(
                "  - path: '{}'\n",
                bundle.to_string_lossy().replace('\'', "''")
            )
        })
        .collect();
    fs::write(path, format!("namespace: gt\nbundles:\n{entries}"))
        .expect("stack should be written");
}

/// A stack of two published bundles: `tool` (which `show` uses) and `extra`.
fn published_studio(scratch: &ScratchDir) -> (PathBuf, PathBuf, PathBuf) {
    let tool = scratch.path().join("share").join("tool").join("1.0.0");
    let extra = scratch.path().join("share").join("extra").join("2.0.0");
    write_published_tool(&tool, "tool", "1.0.0");
    write_published_extra(&extra, "extra", "2.0.0");
    let stack = scratch.path().join("studio.estack");
    write_stack_of(&stack, &[&tool, &extra]);
    (stack, tool, extra)
}

#[test]
fn listing_commands_never_copies_a_bundle() {
    let scratch = ScratchDir::new("envoy_list_does_not_cache");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("--list")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &cache_root)
        .assert()
        .success();

    assert!(
        !cache_root.exists(),
        "--list must not create or fill the cache"
    );
}

/// Whether the directory `show` printed is `expected`, however either is spelled.
///
/// A temp directory may be written with short names that envoy prints in full,
/// so both sides are canonicalized before they are compared.
fn ran_from(assert: &assert_cmd::assert::Assert, expected: &Path) -> bool {
    let printed = stdout_text(assert);
    match (fs::canonicalize(printed.trim()), fs::canonicalize(expected)) {
        (Ok(printed), Ok(expected)) => printed == expected,
        _ => false,
    }
}

#[test]
fn a_command_runs_from_a_cached_copy_of_only_the_bundles_it_uses() {
    let scratch = ScratchDir::new("envoy_run_caches_used_bundles");
    let (stack, tool, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");
    let run = || {
        base_command()
            .arg("--stack")
            .arg(&stack)
            .arg("show")
            .env("ENVOY_CACHE", "on")
            .env("ENVOY_CACHE_ROOT", &cache_root)
            .assert()
            .success()
    };

    let first = run();
    let shown = stdout_text(&first);
    assert!(
        shown.contains(&cache_root.display().to_string()),
        "the command should run from the cache, stdout was:\n{shown}"
    );
    assert!(!ran_from(&first, &tool), "stdout was:\n{shown}");
    assert!(stderr_text(&first).contains("caching gt:tool@1.0.0"));
    assert!(cache_root.join("bundles/gt/tool/v1.0.0/.envoy").is_dir());
    assert!(
        !cache_root.join("bundles/gt/extra").exists(),
        "a bundle the command does not use is not worth copying"
    );

    let second = run();
    assert!(
        !stderr_text(&second).contains("caching"),
        "the second run reuses the copy, stderr was:\n{}",
        stderr_text(&second)
    );
    assert!(stdout_text(&second).contains(&cache_root.display().to_string()));
}

#[test]
fn a_hierarchical_bundle_runs_from_its_matching_cache_path() {
    let scratch = ScratchDir::new("envoy_hierarchical_cache");
    let root = scratch.path();
    let source = root.join("share").join("tool");
    write_published_tool(&source, "tool", "3.11.9");
    fs::write(
        source.join(".bundle"),
        r#"{"bndlid":"envoy:ext:python:tools","version":"3.11.9"}"#,
    )
    .unwrap();
    let stack = root.join("studio.estack");
    write_stack_of(&stack, &[&source]);
    let cache = root.join("cache");
    let entry = cache
        .join("bundles")
        .join("envoy")
        .join("ext")
        .join("python")
        .join("tools")
        .join("v3.11.9");

    let run = base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", &cache)
        .assert()
        .success();
    assert!(ran_from(&run, &entry), "stdout was: {}", stdout_text(&run));
    let listed = base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "list"])
        .assert()
        .success();
    assert!(stdout_text(&listed).contains("envoy:ext:python:tools@3.11.9"));
    base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "verify"])
        .assert()
        .success();
    base_command()
        .arg("--cache-root")
        .arg(&cache)
        .args(["cache", "clear"])
        .assert()
        .success();
    assert!(!entry.exists());
}

#[test]
fn caching_can_be_switched_off() {
    let scratch = ScratchDir::new("envoy_cache_off");
    let (stack, tool, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let assert = base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .env("ENVOY_CACHE_ROOT", &cache_root)
        .env("ENVOY_CACHE", "off")
        .assert()
        .success();

    assert!(
        ran_from(&assert, &tool),
        "stdout was:\n{}",
        stdout_text(&assert)
    );
    assert!(
        !cache_root.exists(),
        "an off switch must not create the cache"
    );
}

#[test]
fn an_unusable_cache_falls_back_to_the_share_with_one_warning() {
    let scratch = ScratchDir::new("envoy_cache_unusable");
    let (stack, tool, _) = published_studio(&scratch);
    let blocker = scratch.path().join("a-file");
    fs::write(&blocker, "not a directory").expect("blocker should be written");

    let assert = base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", blocker.join("cache"))
        .assert()
        .success();

    assert!(
        ran_from(&assert, &tool),
        "the command should still run, from the share; stdout was:\n{}",
        stdout_text(&assert)
    );
    let stderr = stderr_text(&assert);
    assert_eq!(
        stderr.matches("Bundle caching is unavailable").count(),
        1,
        "stderr was:\n{stderr}"
    );
}

/// A stack of two published bundles, `tool` (which `show` uses) and `extra`,
/// that lives, with the stack itself, on a "share" the test can take away.
/// Returns the share and the stack file.
fn studio_on_a_share(scratch: &ScratchDir) -> (PathBuf, PathBuf) {
    let share = scratch.path().join("share");
    let tool = share.join("bndl").join("tool").join("1.0.0");
    write_published_tool(&tool, "tool", "1.0.0");
    let extra = share.join("bndl").join("extra").join("2.0.0");
    write_published_extra(&extra, "extra", "2.0.0");
    let stack = share
        .join("stacks")
        .join("studio")
        .join("2026-09-27")
        .join("studio.estack");
    fs::create_dir_all(stack.parent().expect("stack has a folder"))
        .expect("stack folder should be created");
    write_stack_of(&stack, &[&tool, &extra]);
    (share, stack)
}

#[test]
fn a_stack_that_has_run_starts_again_when_its_share_is_gone() {
    let scratch = ScratchDir::new("envoy_stack_offline");
    let (share, stack) = studio_on_a_share(&scratch);
    let cache_root = scratch.path().join("cache");
    let run = |args: &[&str]| {
        let mut command = caching_command(&cache_root);
        command.arg("--stack").arg(&stack).args(args);
        command.assert()
    };

    run(&["--list"]).success();
    assert!(
        !cache_root.exists(),
        "looking at a stack does not remember it"
    );
    run(&["show"]).success();
    assert!(
        fs::read_dir(cache_root.join("snapshots").join("stacks"))
            .expect("the stack was remembered")
            .count()
            >= 1
    );

    fs::remove_dir_all(&share).expect("the share should be removed");

    let offline = run(&["show"]).success();
    let shown = stdout_text(&offline);
    assert!(
        shown.contains(&cache_root.display().to_string()),
        "the command should run from the cache, stdout was:\n{shown}"
    );
    let stderr = stderr_text(&offline);
    assert!(
        stderr.contains("cannot be reached; using stack 'studio'"),
        "stderr was:\n{stderr}"
    );

    let listed = run(&["--list"]).success();
    assert!(stdout_text(&listed).contains("show"));
    let diagnosed = run(&["--diagnose"]).success();
    assert!(stdout_text(&diagnosed).contains("from a snapshot"));

    // Only a stack that cannot be reached is replaced by its memory.
    let without_a_cache = base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .failure();
    assert!(stderr_text(&without_a_cache).contains("Stack path does not exist"));
    caching_command(&cache_root)
        .arg("--set-stack")
        .arg(&stack)
        .assert()
        .failure();
}

#[test]
fn a_named_stack_starts_again_when_its_stack_root_is_gone() {
    let scratch = ScratchDir::new("envoy_named_stack_offline");
    let (share, _) = studio_on_a_share(&scratch);
    let cache_root = scratch.path().join("cache");
    let roots = share.join("stacks");
    let run = |name: &str| {
        let mut command = caching_command(&cache_root);
        command
            .env("ENVOY_STACK_ROOTS", &roots)
            .arg(format!("-s={name}"))
            .arg("show");
        command.assert()
    };

    run("studio").success();
    fs::remove_dir_all(&share).expect("the share should be removed");

    let offline = run("studio").success();
    assert!(stdout_text(&offline).contains(&cache_root.display().to_string()));
    let stderr = stderr_text(&offline);
    assert!(
        stderr.contains("cannot be reached; using stack 'studio' (published 2026-09-27)"),
        "stderr was:\n{stderr}"
    );

    let unknown = run("never-ran").failure();
    assert!(
        stderr_text(&unknown).contains("no earlier run of it is remembered"),
        "stderr was:\n{}",
        stderr_text(&unknown)
    );

    let listing = caching_command(&cache_root)
        .env("ENVOY_STACK_ROOTS", &roots)
        .arg("--list-stacks")
        .assert()
        .success();
    let listed = stdout_text(&listing);
    assert!(
        listed.contains("Cannot reach the stack root")
            && listed.contains("start without their share"),
        "stdout was:\n{listed}"
    );
    assert!(
        listed.contains("studio") && listed.contains("2026-09-27"),
        "stdout was:\n{listed}"
    );
}

#[test]
fn an_offline_start_never_cleans_up_the_cache() {
    let scratch = ScratchDir::new("envoy_offline_keeps_cache");
    let (share, stack) = studio_on_a_share(&scratch);
    let cache_root = scratch.path().join("cache");
    let run = |args: &[&str]| {
        let mut command = caching_command(&cache_root);
        command.arg("--stack").arg(&stack).args(args);
        command
    };

    // Copy everything and remember the stack, with no cleanup yet.
    run(&["--no-prune", "--noop"]).assert().success();
    let unused = cache_root
        .join("bundles")
        .join("gt")
        .join("extra")
        .join("v2.0.0");
    assert!(unused.is_dir(), "the whole stack was copied");
    fs::remove_dir_all(&share).expect("the share should be removed");

    // With no idle time allowed, cleanup would remove what this run does not use.
    let offline = run(&["show"])
        .env("ENVOY_CACHE_MAX_IDLE_DAYS", "0")
        .assert()
        .success();
    assert!(
        stderr_text(&offline).contains("using stack 'studio'"),
        "stderr was:\n{}",
        stderr_text(&offline)
    );
    assert!(unused.is_dir(), "a copy that cannot be fetched again stays");
    assert!(
        !cache_root.join("last-prune").exists(),
        "no cleanup is even started while the only copies are local"
    );
}

#[test]
fn a_stack_of_checkouts_creates_no_cache_directory() {
    let scratch = ScratchDir::new("envoy_checkouts_no_cache");
    let tool = scratch.path().join("work").join("tool");
    write_published_tool(&tool, "tool", "1.0.0");
    fs::remove_file(tool.join(".bundle")).expect("without its marker the bundle is a checkout");
    let stack = scratch.path().join("dev.estack");
    write_stack_of(&stack, &[&tool]);
    let cache_root = scratch.path().join("cache");

    let assert = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .success();

    assert!(
        ran_from(&assert, &tool),
        "stdout was:\n{}",
        stdout_text(&assert)
    );
    assert!(
        !cache_root.exists(),
        "a stack of checkouts has nothing to cache and nothing to remember"
    );
}

#[test]
fn a_stack_chosen_by_context_says_why_it_cannot_start_without_its_share() {
    let scratch = ScratchDir::new("envoy_context_offline");
    let cache_root = scratch.path().join("cache");

    let assert = caching_command(&cache_root)
        .current_dir(scratch.path())
        .env("ENVOY_STACK_CONTEXT", "gt")
        .env("ENVOY_STACK_ROOTS", scratch.path().join("no-such-share"))
        .arg("--list")
        .assert();

    let stderr = stderr_text(&assert);
    assert!(
        stderr.contains("ENVOY_STACK_CONTEXT selects a stack from ENVOY_STACK_ROOTS")
            && stderr.contains("cannot be reached")
            && stderr.contains("cannot start without its share"),
        "stderr was:\n{stderr}"
    );
    assert!(
        !stderr.contains("Remembered from earlier runs"),
        "nothing has run here, so there is nothing to suggest; stderr was:\n{stderr}"
    );

    // Without a context the roots are not even looked at, so there is nothing to say.
    let quiet = caching_command(&cache_root)
        .current_dir(scratch.path())
        .env("ENVOY_STACK_ROOTS", scratch.path().join("no-such-share"))
        .arg("--list")
        .assert();
    assert!(
        !stderr_text(&quiet).contains("ENVOY_STACK_CONTEXT"),
        "stderr was:\n{}",
        stderr_text(&quiet)
    );
}

#[test]
fn a_stack_chosen_by_context_is_remembered_by_name_and_the_note_says_which() {
    let scratch = ScratchDir::new("envoy_context_remembered");
    let (share, _) = studio_on_a_share(&scratch);
    let cache_root = scratch.path().join("cache");
    let run = |args: &[&str]| {
        let mut command = caching_command(&cache_root);
        command
            .current_dir(scratch.path())
            .env("ENVOY_STACK_ROOTS", share.join("stacks"))
            .args(args);
        command
    };

    // Chosen by context while the share is up.
    run(&["show"])
        .env("ENVOY_STACK_CONTEXT", "gt")
        .assert()
        .success();
    fs::remove_dir_all(&share).expect("the share should be removed");

    // A context is resolved by searching the roots, so it cannot start now, and
    // the note names what can.
    let by_context = run(&["show"]).env("ENVOY_STACK_CONTEXT", "gt").assert();
    let stderr = stderr_text(&by_context);
    assert!(
        stderr.contains("Remembered from earlier runs: studio; start one with --stack <name>"),
        "stderr was:\n{stderr}"
    );

    // The name the context chose does not need them.
    let by_name = run(&["--stack", "studio", "show"]).assert().success();
    assert!(
        stderr_text(&by_name).contains("using stack 'studio'"),
        "stderr was:\n{}",
        stderr_text(&by_name)
    );
    assert!(stdout_text(&by_name).contains(&cache_root.display().to_string()));
}

/// `envoy` with caching on and the cache in `root`.
fn caching_command(root: &Path) -> Command {
    let mut command = base_command();
    command
        .env("ENVOY_CACHE", "on")
        .env("ENVOY_CACHE_ROOT", root);
    command
}

#[test]
fn cache_actions_report_and_clean_up_without_a_stack() {
    let scratch = ScratchDir::new("envoy_cache_actions");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let status = caching_command(&cache_root)
        .args(["cache", "status"])
        .assert()
        .success();
    let stdout = stdout_text(&status);
    assert!(stdout.contains(&cache_root.display().to_string()));
    assert!(stdout.contains("none (the cache has not been created yet)"));
    assert!(!cache_root.exists(), "status must not create the cache");
    // Windows says whether long paths are on; elsewhere there is no limit to report.
    assert_eq!(
        stdout.contains("Long paths: "),
        cfg!(windows),
        "stdout was:\n{stdout}"
    );

    caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .success();

    let status = caching_command(&cache_root)
        .args(["cache", "status"])
        .assert()
        .success();
    assert!(stdout_text(&status).contains("Entries: 1 ("));

    let list = caching_command(&cache_root)
        .args(["cache", "list"])
        .assert()
        .success();
    assert!(stdout_text(&list).contains("gt:tool@1.0.0"));

    let verify = caching_command(&cache_root)
        .args(["cache", "verify"])
        .assert()
        .success();
    assert!(stdout_text(&verify).contains("ok       gt:tool@1.0.0"));

    let cached_file = cache_root.join("bundles/gt/tool/v1.0.0/.envoy/show_env.json");
    fs::remove_file(&cached_file).expect("a cached file should be removable");
    let damaged = caching_command(&cache_root)
        .args(["cache", "verify"])
        .assert()
        .code(1);
    assert!(stdout_text(&damaged).contains("DAMAGED  gt:tool@1.0.0"));

    let dry_run = caching_command(&cache_root)
        .args(["cache", "clear", "--dry-run"])
        .assert()
        .success();
    assert!(stdout_text(&dry_run).contains("Would remove 1 entry"));
    assert!(cache_root.join("bundles/gt/tool/v1.0.0").is_dir());

    let clear = caching_command(&cache_root)
        .args(["cache", "clear"])
        .assert()
        .success();
    assert!(stdout_text(&clear).contains("Removed 1 entry"));
    assert!(!cache_root.join("bundles/gt/tool/v1.0.0").exists());
}

#[test]
fn the_path_limit_is_reported_only_while_a_cap_is_set() {
    let scratch = ScratchDir::new("envoy_path_cap_report");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");
    let status = |cap: Option<&str>| {
        let mut command = caching_command(&cache_root);
        if let Some(cap) = cap {
            command.env("ENVOY_CACHE_MAX_PATH", cap);
        }
        stdout_text(&command.args(["cache", "status"]).assert().success())
    };
    let diagnose = |cap: Option<&str>| {
        let mut command = caching_command(&cache_root);
        if let Some(cap) = cap {
            command.env("ENVOY_CACHE_MAX_PATH", cap);
        }
        stdout_text(
            &command
                .arg("--stack")
                .arg(&stack)
                .arg("--diagnose")
                .assert()
                .success(),
        )
    };

    assert!(!status(None).contains("Path limit:"));
    assert!(
        !status(Some("")).contains("Path limit:"),
        "empty is not set"
    );
    assert!(!diagnose(None).contains("  path limit: "));

    let capped = status(Some("250"));
    assert!(
        capped.contains("Path limit: 250 characters, set by ENVOY_CACHE_MAX_PATH"),
        "stdout was:\n{capped}"
    );
    let diagnosed = diagnose(Some("250"));
    assert!(
        diagnosed.contains("  path limit: 250 characters, set by ENVOY_CACHE_MAX_PATH"),
        "stdout was:\n{diagnosed}"
    );

    for report in [status(Some("lots")), diagnose(Some("lots"))] {
        assert!(
            report.contains("ENVOY_CACHE_MAX_PATH is 'lots'")
                && report.contains("so it is ignored"),
            "stdout was:\n{report}"
        );
    }
}

#[test]
fn a_bundle_deeper_than_the_path_cap_runs_from_its_source_until_the_cap_is_lifted() {
    let scratch = ScratchDir::new("envoy_path_cap_run");
    let (stack, tool, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");
    let run = |cap: Option<&str>| {
        let mut command = caching_command(&cache_root);
        if let Some(cap) = cap {
            command.env("ENVOY_CACHE_MAX_PATH", cap);
        }
        command
            .arg("--stack")
            .arg(&stack)
            .arg("show")
            .assert()
            .success()
    };

    // No path in the store can be as short as this, so nothing is cached.
    let capped = run(Some("40"));
    let stderr = stderr_text(&capped);
    assert!(
        stderr.contains("(set by ENVOY_CACHE_MAX_PATH)"),
        "stderr was:\n{stderr}"
    );
    assert!(stderr.contains("ENVOY_CACHE_ROOT"), "stderr was:\n{stderr}");
    assert!(
        ran_from(&capped, &tool),
        "it runs from the share, stdout was:\n{}",
        stdout_text(&capped)
    );
    assert!(!cache_root.join("bundles/gt/tool/v1.0.0").exists());

    // The refusal is remembered, so the next run does not say it again.
    let again = run(Some("40"));
    assert!(
        !stderr_text(&again).contains("ENVOY_CACHE_MAX_PATH"),
        "stderr was:\n{}",
        stderr_text(&again)
    );

    let status = caching_command(&cache_root)
        .env("ENVOY_CACHE_MAX_PATH", "40")
        .args(["cache", "status"])
        .assert()
        .success();
    let listing = stdout_text(&status);
    assert!(
        listing.contains("Bundles that do not fit in this directory: 1")
            && listing.contains("(set by ENVOY_CACHE_MAX_PATH)"),
        "stdout was:\n{listing}"
    );

    // Without the cap the same bundle is cached.
    let lifted = run(None);
    assert!(
        stderr_text(&lifted).contains("caching gt:tool@1.0.0"),
        "stderr was:\n{}",
        stderr_text(&lifted)
    );
    assert!(cache_root.join("bundles/gt/tool/v1.0.0/.envoy").is_dir());
}

#[test]
fn cache_is_only_the_cache_command_when_an_action_follows() {
    let scratch = ScratchDir::new("envoy_cache_word");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let assert = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .args(["cache", "bogus"])
        .assert()
        .code(1);

    assert!(stderr_text(&assert).contains("Command 'cache' not found"));
}

#[test]
fn noop_warms_the_whole_stack_and_runs_nothing() {
    let scratch = ScratchDir::new("envoy_noop_stack");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let assert = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("--noop")
        .assert()
        .success();

    let stdout = stdout_text(&assert);
    assert!(stdout.contains("Copied 2 bundles"), "stdout was:\n{stdout}");
    assert!(cache_root.join("bundles/gt/tool/v1.0.0").is_dir());
    assert!(
        cache_root.join("bundles/gt/extra/v2.0.0").is_dir(),
        "a bundle no command needs is still warmed when none is named"
    );

    let again = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .args(["cache", "warm"])
        .assert()
        .success();
    assert!(stdout_text(&again).contains("Copied 0 bundles"));
    assert!(stdout_text(&again).contains("2 already cached"));
}

#[test]
fn noop_with_a_command_warms_only_what_it_needs() {
    let scratch = ScratchDir::new("envoy_noop_command");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .args(["--noop", "show"])
        .assert()
        .success();

    assert!(cache_root.join("bundles/gt/tool/v1.0.0").is_dir());
    assert!(!cache_root.join("bundles/gt/extra").exists());

    let missing = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .args(["--noop", "nothing-like-it"])
        .assert()
        .code(1);
    assert!(stderr_text(&missing).contains("Command 'nothing-like-it' not found"));
}

#[test]
fn noop_says_so_when_caching_is_off() {
    let scratch = ScratchDir::new("envoy_noop_off");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let assert = base_command()
        .arg("--stack")
        .arg(&stack)
        .arg("--noop")
        .env("ENVOY_CACHE_ROOT", &cache_root)
        .assert()
        .success();

    assert!(stdout_text(&assert).contains("Caching is off"));
    assert!(!cache_root.exists());
}

#[test]
fn flags_override_the_environment_for_one_run() {
    let scratch = ScratchDir::new("envoy_cache_flags");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("flagged");

    // The base command sets ENVOY_CACHE=off, so --cache on has to beat it.
    base_command()
        .args(["--cache", "on", "--no-prune", "--cache-root"])
        .arg(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .success();

    assert!(cache_root.join("bundles/gt/tool/v1.0.0").is_dir());
    assert!(
        !cache_root.join("last-prune").exists(),
        "--no-prune must leave the background prune alone"
    );

    let pruning_root = scratch.path().join("pruning");
    caching_command(&pruning_root)
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .success();
    assert!(pruning_root.join("last-prune").is_file());

    let bad = base_command()
        .args(["--cache", "maybe", "show"])
        .assert()
        .code(1);
    assert!(stderr_text(&bad).contains("--cache takes 'on' or 'off', not 'maybe'"));
}

#[test]
fn diagnose_shows_how_each_bundle_stands_with_the_cache() {
    let scratch = ScratchDir::new("envoy_diagnose_standing");
    let (stack, _, _) = published_studio(&scratch);
    let cache_root = scratch.path().join("cache");

    let before = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("--diagnose")
        .assert()
        .success();
    let stdout = stdout_text(&before);
    assert!(stdout.contains("[not cached yet]"), "stdout was:\n{stdout}");
    assert!(!cache_root.exists(), "diagnosing must not create the cache");
    // Windows says whether long paths are on; elsewhere there is no limit to report.
    assert_eq!(
        stdout.contains("  long paths: "),
        cfg!(windows),
        "stdout was:\n{stdout}"
    );

    caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("show")
        .assert()
        .success();

    let after = caching_command(&cache_root)
        .arg("--stack")
        .arg(&stack)
        .arg("--diagnose")
        .assert()
        .success();
    let stdout = stdout_text(&after);
    assert!(stdout.contains("[cached]"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains("[not cached yet]"),
        "the bundle `show` does not use is still waiting:\n{stdout}"
    );
}

/// A developer's own checkout must never be silently swapped for a cached
/// snapshot, even when a bundle-cache entry exists under the same bndlid.
#[test]
fn verbose_run_never_substitutes_a_checkout_bundle_for_a_cache_entry() {
    let scratch = ScratchDir::new("envoy_checkout_not_cached");

    // A checkout bundle: `.git` marker only, no `.bundle` marker.
    let bundle_root = scratch.path().join("gt").join("maya");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"from_checkout_root": {"environment": []}}"#,
    )
    .expect("original commands.json should be written");

    // A cache entry under the same bndlid that must be ignored.
    let cached_source = scratch.path().join("cached_source");
    let cached_envoy_dir = cached_source.join(".envoy");
    fs::create_dir_all(&cached_envoy_dir).expect("cached .envoy dir should be created");
    fs::write(
        cached_envoy_dir.join("commands.json"),
        r#"{"known_from_cache": {"environment": []}}"#,
    )
    .expect("cached commands.json should be written");

    let cache_root = scratch.path().join("bundle_cache");
    let mut cache = BundleCache::new(&cache_root).expect("bundle cache should open");
    cache
        .store("gt:maya", "1.0.0", &cached_source)
        .expect("storing the cache entry should succeed");

    let assert = base_command()
        .args(["--verbose", "--list"])
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .env("ENVOY_BUNDLE_CACHE", &cache_root)
        .assert()
        .success();

    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("from_checkout_root"),
        "the developer's own checkout should still be loaded, stdout was:\n{stdout}"
    );
    assert!(
        !stdout.contains("known_from_cache"),
        "a checkout bundle must never be substituted for a cached snapshot, \
stdout was:\n{stdout}"
    );
}

#[test]
fn diagnose_without_command_summarizes_stack_bundles_and_team() {
    let scratch = ScratchDir::new("envoy_diagnose_summary");

    let bundle_root = scratch.path().join("gt").join("maya");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");
    fs::write(envoy_dir.join("team.json"), r#"{"name": "bfd"}"#)
        .expect("team.json should be written");
    let stack_path = scratch.path().join("studio.estack");
    write_stack(&stack_path, "bfd", &bundle_root);

    let cache_root = scratch.path().join("bundle_cache");

    let assert = base_command()
        .args(["--stack"])
        .arg(&stack_path)
        .arg("--diagnose")
        .env("ENVOY_BUNDLE_CACHE", &cache_root)
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(stdout.contains("envoy diagnose"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains("Bundles discovered: 1"),
        "stdout was:\n{stdout}"
    );
    assert!(stdout.contains("gt:maya"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains("Commands registered: 1"),
        "stdout was:\n{stdout}"
    );
    assert!(stdout.contains("Team config: bfd"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains("Current stack: studio"),
        "stdout was:\n{stdout}"
    );
    assert!(stdout.contains("Bundle cache:"), "stdout was:\n{stdout}");
    assert!(stdout.contains("VCS detected:"), "stdout was:\n{stdout}");
    assert!(
        stdout.contains("Telemetry (automatic envoy.command.run export): disabled"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Bundle root reachability:"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Pass a COMMAND"),
        "should prompt for a command to see its resolved environment, stdout was:\n{stdout}"
    );
}

#[test]
fn diagnose_with_command_shows_resolved_environment() {
    let scratch = ScratchDir::new("envoy_diagnose_command");

    let bundle_root = scratch.path().join("gt").join("maya");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": ["known_env.json"]}}"#,
    )
    .expect("commands.json should be written");
    fs::write(
        envoy_dir.join("known_env.json"),
        r#"{"DIAGNOSE_SMOKE_TEST": "hello"}"#,
    )
    .expect("known_env.json should be written");

    let assert = base_command()
        .args(["--diagnose", "known"])
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("Environment resolution for 'known'"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("DIAGNOSE_SMOKE_TEST = hello"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Use --trace VAR known"),
        "stdout was:\n{stdout}"
    );
}

#[test]
fn shell_mode_launches_a_shell_with_the_resolved_environment_applied() {
    let scratch = ScratchDir::new("envoy_shell_mode");

    let bundle_root = scratch.path().join("gt").join("maya");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"mytool": {"environment": ["mytool_env.json"]}}"#,
    )
    .expect("commands.json should be written");
    fs::write(
        envoy_dir.join("mytool_env.json"),
        r#"{"SHELL_MODE_MARKER": "hello-from-shell-mode"}"#,
    )
    .expect("mytool_env.json should be written");

    #[cfg(windows)]
    let shell_input = "echo %SHELL_MODE_MARKER%\r\nexit\r\n";
    #[cfg(not(windows))]
    let shell_input = "echo $SHELL_MODE_MARKER\nexit\n";

    let assert = base_command()
        .args(["--shell", "mytool"])
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .write_stdin(shell_input)
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("Entering shell inside mytool's resolved environment"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("hello-from-shell-mode"),
        "stdout was:\n{stdout}"
    );
}

#[test]
fn shell_mode_reports_command_not_found() {
    let scratch = ScratchDir::new("envoy_shell_missing_command");
    let bundle_root = scratch.path().join("gt").join("maya");
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");

    let assert = base_command()
        .args(["--shell", "does-not-exist"])
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("Command 'does-not-exist' not found"),
        "stderr was:\n{stderr}"
    );
}

/// Regression test: `run_shell` previously called `prepare_env` unconditionally
/// for any COMMAND, including a raw executable path with no `--env` override.
/// `run_command`'s equivalent case skips `prepare_env` entirely and inherits
/// the system env directly -- `prepare_env`/`collect_env_files` require the
/// command name to be a *registered* command (raw paths never are), so
/// `--shell` on a raw path always failed with an environment-build error
/// before this was fixed to mirror `run_command`'s special case.
#[test]
fn shell_mode_with_a_raw_executable_path_inherits_the_system_environment() {
    let scratch = ScratchDir::new("envoy_shell_raw_path");

    #[cfg(windows)]
    let raw_path =
        env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"));
    #[cfg(not(windows))]
    let raw_path = String::from("/bin/sh");

    #[cfg(windows)]
    let shell_input = "exit\r\n";
    #[cfg(not(windows))]
    let shell_input = "exit\n";

    let assert = base_command()
        .args(["--shell", &raw_path])
        .current_dir(scratch.path())
        .write_stdin(shell_input)
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains(&format!(
            "Entering shell inside {raw_path}'s resolved environment"
        )),
        "stdout was:\n{stdout}"
    );
    assert!(
        !stdout.contains("Failed to prepare environment"),
        "stdout was:\n{stdout}"
    );
}

/// Writes a bundle whose `mytool` command sets `SOURCE_MARKER` to `value`,
/// for asserting which of two candidate bundle roots actually won.
fn write_marker_bundle(bundle_root: &Path, value: &str) {
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"mytool": {"environment": ["mytool_env.json"]}}"#,
    )
    .expect("commands.json should be written");
    fs::write(
        envoy_dir.join("mytool_env.json"),
        format!(r#"{{"SOURCE_MARKER": "{value}"}}"#),
    )
    .expect("mytool_env.json should be written");
}

#[test]
fn override_bundle_substitutes_a_stack_discovered_bundles_root() {
    let scratch = ScratchDir::new("envoy_override_bundle_stack");
    let bundle_root = scratch.path().join("gt").join("maya");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    write_marker_bundle(&bundle_root, "original-bundle");

    let override_root = scratch.path().join("dev_checkout");
    write_marker_bundle(&override_root, "overridden-bundle");

    let stack_path = scratch.path().join("studio.estack");
    write_stack(&stack_path, "bfd", &bundle_root);

    let assert = base_command()
        .arg("--stack")
        .arg(&stack_path)
        .arg("-o")
        .arg(format!("gt:maya={}", override_root.display()))
        .args(["--diagnose", "mytool"])
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("SOURCE_MARKER = overridden-bundle"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(&override_root.display().to_string()),
        "diagnose should report the substituted root, stdout was:\n{stdout}"
    );
}

#[test]
fn override_bundle_substitutes_a_root_discovered_bundles_root() {
    let scratch = ScratchDir::new("envoy_override_bundle_roots");
    let bundle_root = scratch.path().join("gt").join("maya");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    write_marker_bundle(&bundle_root, "original-bundle");

    let override_root = scratch.path().join("dev_checkout");
    write_marker_bundle(&override_root, "overridden-bundle");

    let assert = base_command()
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .arg("--override-bundle")
        .arg(format!("gt:maya={}", override_root.display()))
        .args(["--diagnose", "mytool"])
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("SOURCE_MARKER = overridden-bundle"),
        "stdout was:\n{stdout}"
    );
}

#[test]
fn override_bundle_repeated_for_the_same_bndlid_uses_the_last_value() {
    let scratch = ScratchDir::new("envoy_override_bundle_last_wins");
    let bundle_root = scratch.path().join("gt").join("maya");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    write_marker_bundle(&bundle_root, "original-bundle");

    let override_a = scratch.path().join("dev_a");
    write_marker_bundle(&override_a, "override-a");
    let override_b = scratch.path().join("dev_b");
    write_marker_bundle(&override_b, "override-b-wins");

    let assert = base_command()
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .arg("-o")
        .arg(format!("gt:maya={}", override_a.display()))
        .arg("-o")
        .arg(format!("gt:maya={}", override_b.display()))
        .args(["--diagnose", "mytool"])
        .assert()
        .success();
    let stdout = stdout_text(&assert);

    assert!(
        stdout.contains("SOURCE_MARKER = override-b-wins"),
        "stdout was:\n{stdout}"
    );
}

#[test]
fn override_bundle_reports_an_unmatched_bndlid() {
    let scratch = ScratchDir::new("envoy_override_bundle_unmatched");
    let bundle_root = scratch.path().join("gt").join("maya");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    write_marker_bundle(&bundle_root, "original-bundle");
    let override_root = scratch.path().join("dev_checkout");
    write_marker_bundle(&override_root, "overridden-bundle");

    let assert = base_command()
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .arg("--override-bundle")
        .arg(format!("gt:does-not-exist={}", override_root.display()))
        .args(["--list"])
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("'gt:does-not-exist' does not match any discovered bundle"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn override_bundle_reports_an_invalid_override_path() {
    let scratch = ScratchDir::new("envoy_override_bundle_invalid_path");
    let bundle_root = scratch.path().join("gt").join("maya");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    write_marker_bundle(&bundle_root, "original-bundle");
    let not_a_bundle = scratch.path().join("just_a_folder");
    fs::create_dir_all(&not_a_bundle).expect("plain folder should be created");

    let assert = base_command()
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .arg("--override-bundle")
        .arg(format!("gt:maya={}", not_a_bundle.display()))
        .args(["--list"])
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("override path is not a valid bundle"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn override_bundle_rejects_a_malformed_value() {
    let scratch = ScratchDir::new("envoy_override_bundle_malformed");

    let assert = base_command()
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .args(["--override-bundle", "no-equals-sign", "--list"])
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("expected BNDLID=PATH"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn override_bundle_errors_when_no_bundles_were_discovered() {
    let scratch = ScratchDir::new("envoy_override_bundle_no_bundles");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");

    let assert = base_command()
        .arg("--commands-file")
        .arg(envoy_dir.join("commands.json"))
        .arg("--override-bundle")
        .arg("gt:maya=C:/dev/maya")
        .args(["--list"])
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("--override-bundle requires bundles discovered"),
        "stderr was:\n{stderr}"
    );
}

#[test]
fn diagnose_with_unknown_command_fails_with_clear_error() {
    let scratch = ScratchDir::new("envoy_diagnose_unknown");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");

    let assert = base_command()
        .args(["--diagnose", "does_not_exist"])
        .current_dir(scratch.path())
        .assert()
        .failure();
    let stderr = stderr_text(&assert);

    assert!(
        stderr.contains("Command 'does_not_exist' not found"),
        "stderr was:\n{stderr}"
    );
}

fn raw_exit_code_args(code: u32) -> Vec<String> {
    #[cfg(windows)]
    {
        let comspec =
            env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"));
        vec![
            comspec,
            "/c".to_string(),
            "exit".to_string(),
            code.to_string(),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("exit {code}"),
        ]
    }
}

#[test]
fn telemetry_is_off_by_default_and_writes_no_files() {
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let args = raw_exit_code_args(0);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .args(&args)
        .assert()
        .success();

    // Closed-by-default: with no ENVOY_TELEMETRY_ENDPOINT resolved, nothing
    // should ever be written, even though the drop dir exists.
    assert_eq!(telemetry_files_in(drop_dir.path()).len(), 0);
}

#[test]
fn telemetry_incognito_flag_suppresses_recording_even_with_an_endpoint_configured() {
    let config_root = ScratchDir::new("envoy_telemetry_incognito");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let args = raw_exit_code_args(0);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .arg("--incognito")
        .args(&args)
        .assert()
        .success();

    assert_eq!(
        telemetry_files_in(drop_dir.path()).len(),
        0,
        "--incognito should suppress telemetry even with a resolvable endpoint"
    );
}

#[test]
fn telemetry_tag_flag_is_attached_to_the_recorded_event() {
    let config_root = ScratchDir::new("envoy_telemetry_tag");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let args = raw_exit_code_args(0);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(["--tag", "nightly-build"])
        .args(&args)
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    assert_eq!(value["attributes"]["envoy.tag"]["Str"], "nightly-build");
}

/// Regression test: `--tag` previously only reached the telemetry record
/// via `run_command`'s `ExecutionOptions`, so it silently did nothing for
/// any built-in branch of `run_cli` (`--list-configs`, `--docs`, `--list`,
/// etc.) even though those branches still record their own
/// `envoy.command.run` event. `--list-configs` is used here as a
/// representative built-in that returns before bundle/registry resolution.
#[test]
fn telemetry_tag_flag_is_attached_for_a_built_in_command_not_just_managed_commands() {
    let config_root = ScratchDir::new("envoy_telemetry_tag_builtin");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(["--tag", "nightly-build", "--list-configs"])
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    assert_eq!(
        value["attributes"]["envoy.command.kind"]["Str"],
        "list_configs"
    );
    assert_eq!(value["attributes"]["envoy.tag"]["Str"], "nightly-build");
}

#[test]
fn telemetry_tag_flag_is_truncated_to_the_documented_max_length() {
    let config_root = ScratchDir::new("envoy_telemetry_tag_overlong");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let overlong_tag = "a".repeat(500);
    let args = raw_exit_code_args(0);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(["--tag", &overlong_tag])
        .args(&args)
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    let recorded_tag = value["attributes"]["envoy.tag"]["Str"]
        .as_str()
        .expect("envoy.tag should be a string attribute");
    assert_eq!(recorded_tag.chars().count(), 200);
    assert_eq!(recorded_tag, "a".repeat(200));
}

#[test]
fn telemetry_file_drop_records_a_successful_raw_executable_command() {
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let args = raw_exit_code_args(0);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(&args)
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    assert_eq!(value["name"], "envoy.command.run");
    assert_eq!(
        value["attributes"]["envoy.command.kind"]["Str"],
        "raw_executable"
    );
    assert_eq!(value["attributes"]["envoy.success"]["Bool"], true);
    assert_eq!(value["attributes"]["envoy.exit_code"]["Int"], 0);
}

#[test]
fn telemetry_records_a_nonzero_exit_managed_command() {
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let args = raw_exit_code_args(7);

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(&args)
        .assert()
        .code(7);

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    assert_eq!(value["attributes"]["envoy.success"]["Bool"], false);
    assert_eq!(value["attributes"]["envoy.exit_code"]["Int"], 7);
}

#[test]
fn telemetry_records_a_missing_command_resolution_failure() {
    let scratch = ScratchDir::new("envoy_telemetry_missing_command");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .arg("missing_command")
        .current_dir(scratch.path())
        .assert()
        .failure();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    let value: serde_json::Value =
        serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
    assert_eq!(
        value["attributes"]["envoy.error_category"]["Str"],
        "command_not_found"
    );
}

#[test]
fn telemetry_records_built_in_list_and_diagnose_commands() {
    let scratch = ScratchDir::new("envoy_telemetry_builtins");
    let envoy_dir = scratch.path().join(".envoy");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");
    fs::write(
        envoy_dir.join("commands.json"),
        r#"{"known": {"environment": []}}"#,
    )
    .expect("commands.json should be written");
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .arg("--list")
        .current_dir(scratch.path())
        .assert()
        .success();

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .arg("--diagnose")
        .current_dir(scratch.path())
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(
        files.len(),
        2,
        "expected one telemetry file per built-in invocation"
    );

    let kinds: Vec<String> = files
        .iter()
        .map(|path| {
            let contents = fs::read_to_string(path).expect("telemetry file should be readable");
            let value: serde_json::Value =
                serde_json::from_str(&contents).expect("telemetry file should be valid JSON");
            value["attributes"]["envoy.command.kind"]["Str"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert!(kinds.contains(&"list".to_string()), "kinds were: {kinds:?}");
    assert!(
        kinds.contains(&"diagnose".to_string()),
        "kinds were: {kinds:?}"
    );
}

#[test]
fn telemetry_unreachable_destination_never_changes_command_behavior_or_exit_code() {
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let blocking_file = config_root.path().join("blocked-by-a-file");
    fs::write(&blocking_file, b"not a directory").expect("blocking file should be written");
    let unreachable_dir = blocking_file.join("telemetry-drop");

    let args = raw_exit_code_args(3);

    // The command's own exit code must be completely unaffected by an
    // unreachable telemetry destination.
    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", &unreachable_dir)
        .args(&args)
        .assert()
        .code(3);

    // The failed delivery should have been spooled rather than silently
    // discarded. Filter to `.json` record files, ignoring the sidecar
    // `.lock` file the spool also creates in the same directory.
    let spool_dir = config_root.path().join("telemetry").join("spool");
    let spooled = telemetry_files_in(&spool_dir).len();
    assert_eq!(spooled, 1, "expected the failed delivery to be spooled");
}

#[test]
fn telemetry_redacts_secret_looking_arguments_before_export() {
    let config_root = ScratchDir::new("envoy_telemetry_config_root");
    let drop_dir = ScratchDir::new("envoy_telemetry_drop_dir");
    let secret = "super-secret-token-value-123";

    #[cfg(windows)]
    let args: Vec<String> = {
        let comspec =
            env::var("ComSpec").unwrap_or_else(|_| String::from(r"C:\Windows\System32\cmd.exe"));
        vec![
            comspec,
            "/c".to_string(),
            "exit".to_string(),
            "0".to_string(),
        ]
    };
    #[cfg(not(windows))]
    let args: Vec<String> = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "exit 0".to_string(),
    ];

    base_command()
        .env("ENVOY_CONFIG_ROOT", config_root.path())
        .env("ENVOY_TELEMETRY_ENDPOINT", drop_dir.path())
        .args(&args)
        .arg("--token")
        .arg(secret)
        .assert()
        .success();

    let files = telemetry_files_in(drop_dir.path());
    assert_eq!(files.len(), 1, "expected exactly one telemetry file");
    let contents = fs::read_to_string(&files[0]).expect("telemetry file should be readable");
    assert!(
        !contents.contains(secret),
        "telemetry payload must never contain the raw secret value:\n{contents}"
    );
    assert!(contents.contains("REDACTED"));
}

/// A copy of the envoy executable laid out as a release is: `bin/envoy`, with
/// the Python API unpacked in `py/` beside it.
fn release_copy(root: &Path) -> PathBuf {
    // Not `Command::cargo_bin`: where a target runner is configured (`cross`),
    // that returns the runner script and passes the executable to it.
    let built = Path::new(env!("CARGO_BIN_EXE_envoy"));
    let exe = root
        .join("bin")
        .join(built.file_name().expect("the binary has a file name"));
    fs::create_dir_all(root.join("bin")).expect("bin dir should be created");
    startable::copy_startable(built, &exe, "--version");

    let package = root.join("py").join("envoy");
    fs::create_dir_all(&package).expect("package dir should be created");
    fs::write(package.join("__init__.py"), "").expect("package should be written");
    exe
}

/// Writes a checkout bundle whose `probe` command prints `PYTHONPATH`,
/// `ENVOY_PYTHON_PATH` and `PATH`, each on a line of its own.
fn write_python_probe(bundle_root: &Path) {
    let envoy_dir = bundle_root.join(".envoy");
    fs::create_dir_all(bundle_root.join(".git")).expect(".git dir should be created");
    fs::create_dir_all(bundle_root.join("lib")).expect("lib dir should be created");
    fs::create_dir_all(&envoy_dir).expect(".envoy dir should be created");

    let script = if cfg!(windows) {
        "probe.bat"
    } else {
        "probe.sh"
    };
    let body = if cfg!(windows) {
        "@echo PYTHONPATH=%PYTHONPATH%\r\n@echo ENVOY_PYTHON_PATH=%ENVOY_PYTHON_PATH%\r\n@echo PATH=%PATH%\r\n"
    } else {
        "#!/bin/sh\necho \"PYTHONPATH=$PYTHONPATH\"\necho \"ENVOY_PYTHON_PATH=$ENVOY_PYTHON_PATH\"\necho \"PATH=$PATH\"\n"
    };
    fs::write(bundle_root.join(script), body).expect("script should be written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bundle_root.join(script), fs::Permissions::from_mode(0o755))
            .expect("script should be executable");
    }

    fs::write(
        envoy_dir.join("commands.json"),
        format!(
            r#"{{"probe": {{"environment": ["probe_env.json"], "alias": ["${{__BUNDLE__}}/{script}"]}}}}"#
        ),
    )
    .expect("commands.json should be written");
    fs::write(
        envoy_dir.join("probe_env.json"),
        r#"{"PYTHONPATH": ["${__BUNDLE__}/lib"]}"#,
    )
    .expect("probe_env.json should be written");
}

/// What the probe printed for `name`.
fn probed(assert: &assert_cmd::assert::Assert, name: &str) -> String {
    let prefix = format!("{name}=");
    let printed = stdout_text(assert);
    printed
        .lines()
        .find_map(|line| line.trim().strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| {
            panic!(
                "the probe printed no {name} (exit status {}), stdout was:\n{printed}\nstderr was:\n{}",
                assert.get_output().status,
                stderr_text(assert)
            )
        })
        .to_string()
}

/// The directories of a path list, however each is spelled.
fn directories(list: &str) -> Vec<PathBuf> {
    env::split_paths(list)
        .map(|entry| fs::canonicalize(&entry).unwrap_or(entry))
        .collect()
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).expect("the path should exist")
}

#[test]
fn a_release_gives_the_commands_it_launches_its_python_api() {
    let scratch = ScratchDir::new("envoy_release_python_api");
    let bundle = scratch.path().join("gt").join("probe");
    write_python_probe(&bundle);
    let app = scratch.path().join("app");
    let envoy = release_copy(&app);
    let run = |args: &[&str]| {
        let mut command = isolated(Command::new(&envoy));
        command.args(args).env("ENVOY_BNDL_ROOTS", scratch.path());
        command
    };
    let api = canonical(&app.join("py"));

    let launched = run(&["probe"]).assert().success();
    assert_eq!(
        directories(&probed(&launched, "PYTHONPATH")),
        [canonical(&bundle.join("lib")), api.clone()],
        "the stack's own entries come first"
    );
    assert_eq!(
        canonical(Path::new(&probed(&launched, "ENVOY_PYTHON_PATH"))),
        api
    );

    let traced = run(&["--trace", "PYTHONPATH", "probe"]).assert().success();
    let stdout = stdout_text(&traced);
    assert!(
        stdout.contains("Added by this envoy"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("ENVOY_PYTHON_API=off"),
        "stdout was:\n{stdout}"
    );

    let opted_out = run(&["probe"])
        .env("ENVOY_PYTHON_API", "off")
        .assert()
        .success();
    assert_eq!(
        directories(&probed(&opted_out, "PYTHONPATH")),
        [canonical(&bundle.join("lib"))]
    );
    assert_eq!(probed(&opted_out, "ENVOY_PYTHON_PATH"), "");
}

#[test]
fn a_release_puts_its_own_bin_ahead_of_an_envoy_the_stack_lists() {
    let scratch = ScratchDir::new("envoy_release_own_bin");
    let bundle = scratch.path().join("gt").join("probe");
    write_python_probe(&bundle);
    // A stack that pins an envoy of its own, whose bin is on PATH.
    let pinned = bundle.join("pinned").join("bin");
    fs::create_dir_all(&pinned).expect("pinned bin should be created");
    fs::write(
        bundle.join(".envoy").join("probe_env.json"),
        r#"{"PYTHONPATH": ["${__BUNDLE__}/lib"], "PATH": ["${__BUNDLE__}/pinned/bin"]}"#,
    )
    .expect("probe_env.json should be rewritten");
    let app = scratch.path().join("app");
    let envoy = release_copy(&app);
    fs::write(app.join(".bundle"), "{}").expect("a release has its marker");
    let run = |args: &[&str]| {
        let mut command = isolated(Command::new(&envoy));
        command.args(args).env("ENVOY_BNDL_ROOTS", scratch.path());
        command
    };

    let launched = run(&["probe"]).assert().success();
    assert_eq!(
        directories(&probed(&launched, "PATH")),
        [canonical(&app.join("bin")), canonical(&pinned)],
        "this envoy first, so a nested envoy is this one, then what the stack lists"
    );

    let traced = run(&["--trace", "PATH", "probe"]).assert().success();
    let stdout = stdout_text(&traced);
    assert!(
        stdout.contains("a nested envoy is this one"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("ENVOY_OWN_BIN=off"),
        "stdout was:\n{stdout}"
    );

    let opted_out = run(&["probe"])
        .env("ENVOY_OWN_BIN", "off")
        .assert()
        .success();
    assert_eq!(
        directories(&probed(&opted_out, "PATH")),
        [canonical(&pinned)]
    );
}

#[test]
fn a_build_that_is_not_a_release_adds_no_python_api() {
    let scratch = ScratchDir::new("envoy_plain_build_python_api");
    let bundle = scratch.path().join("gt").join("probe");
    write_python_probe(&bundle);

    let launched = base_command()
        .arg("probe")
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .assert()
        .success();

    assert_eq!(
        directories(&probed(&launched, "PYTHONPATH")),
        [canonical(&bundle.join("lib"))]
    );
    assert_eq!(probed(&launched, "ENVOY_PYTHON_PATH"), "");

    let traced = base_command()
        .args(["--trace", "PYTHONPATH", "probe"])
        .env("ENVOY_BNDL_ROOTS", scratch.path())
        .assert()
        .success();
    assert!(
        !stdout_text(&traced).contains("Added by this envoy"),
        "stdout was:\n{}",
        stdout_text(&traced)
    );
}
