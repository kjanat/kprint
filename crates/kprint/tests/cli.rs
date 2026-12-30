use std::process::Command;

fn cli() -> Command {
  let mut cmd = Command::new(env!("CARGO_BIN_EXE_kprint"));
  cmd
    .env_remove("KPRINT_CONFIG_DISCOVERY")
    .env_remove("DPRINT_CONFIG_DISCOVERY")
    .env_remove("FORCE_COLOR");
  cmd
}

#[test]
fn version_aliases_keep_the_release_script_contract() {
  let version = kprint::cli_version();
  for arg in ["version", "-v", "-V", "--version"] {
    let output = cli()
      .env("KPRINT_CONFIG_DISCOVERY", "invalid")
      .env("KPRINT_CACHE_DIR", "relative")
      .arg(arg)
      .output()
      .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), format!("kprint {version}"));
  }
}

#[test]
fn help_and_completions_use_the_command_schema() {
  let output = cli().args(["fmt", "--help"]).output().unwrap();
  assert!(output.status.success(), "{output:?}");
  let help = String::from_utf8(output.stdout).unwrap();
  assert_choices(&help);
  assert!(!help.contains("DPRINT_"));
  let reply = cli().args(["__complete", "--blocked-flags", "--", "fmt", "--staged"]).output().unwrap();
  assert!(reply.status.success(), "{reply:?}");
  assert!(String::from_utf8(reply.stdout).unwrap().lines().any(|name| name == "dirty"));
}

#[test]
fn invalid_invocations_exit_before_reading_input() {
  for args in [
    vec!["fmt", "--staged", "--dirty"],
    vec!["fmt", "--stdin-files", "--stdin", "ts"],
    vec!["completions", "elvish"],
  ] {
    let output = cli().args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(10), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
  }
}

#[test]
fn silent_config_failure_preserves_exit_code_and_clean_streams() {
  let output = cli()
    .args(["fmt", "-L", "silent", "--stdin", "ts", "-c", "./missing-kprint-test-config.toml"])
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(11), "{output:?}");
  assert!(output.stdout.is_empty() && output.stderr.is_empty(), "{output:?}");
}

#[test]
#[allow(clippy::disallowed_methods, reason = "The child process reads a real configuration and plugin")]
fn invalid_inherited_discovery_warns_and_preserves_explicit_config() {
  let project = tempfile::tempdir().unwrap();
  std::fs::copy(
    concat!(env!("CARGO_MANIFEST_DIR"), "/../test-plugin/test_plugin.wasm"),
    project.path().join("test.wasm"),
  )
  .unwrap();
  std::fs::write(project.path().join("custom.json"), r#"{"plugins":["./test.wasm"]}"#).unwrap();
  let mut cmd = cli();
  cmd
    .current_dir(project.path())
    .env("KPRINT_CACHE_DIR", project.path().join("cache"))
    .args(["fmt", "--stdin", "txt", "-c", "./custom.json"])
    .env("DPRINT_CONFIG_DISCOVERY", "invalid");
  let legacy = cmd.output().unwrap();
  assert!(legacy.status.success(), "{legacy:?}");
  let message = String::from_utf8(legacy.stderr).unwrap();
  assert!(message.contains("Ignoring invalid KPRINT_CONFIG_DISCOVERY") && !message.contains("DPRINT_"));
  for blank in ["", "  "] {
    let output = cmd.env("KPRINT_CONFIG_DISCOVERY", blank).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stderr, message.as_bytes());
  }
  let preferred = cmd.env("KPRINT_CONFIG_DISCOVERY", "false").output().unwrap();
  assert!(preferred.status.success() && preferred.stderr.is_empty(), "{preferred:?}");
  let quiet = cmd.env("KPRINT_CONFIG_DISCOVERY", "invalid").args(["--log-level", "error"]).output().unwrap();
  assert!(quiet.status.success() && quiet.stderr.is_empty(), "{quiet:?}");
  let invalid_flag = cmd.arg("--config-discovery=invalid").output().unwrap();
  assert_eq!(invalid_flag.status.code(), Some(10), "{invalid_flag:?}");
}

#[test]
#[allow(clippy::disallowed_methods, reason = "The child process needs a real project and Wasm file on disk")]
fn plugin_documentation_is_opt_in() {
  let project = tempfile::tempdir().unwrap();
  std::fs::copy(
    concat!(env!("CARGO_MANIFEST_DIR"), "/../test-plugin/test_plugin.wasm"),
    project.path().join("test.wasm"),
  )
  .unwrap();
  std::fs::write(project.path().join("kprint.json"), r#"{"plugins":["./test.wasm"]}"#).unwrap();
  for args in [vec![], vec!["--help"], vec!["-h"], vec!["help"], vec!["--help=all"], vec!["help", "--help=all"]] {
    let expanded = args.contains(&"--help=all");
    let output = cli()
      .current_dir(project.path())
      .env("HTTPS_PROXY", "http://127.0.0.1:1")
      .env("NO_PROXY", "")
      .env(
        "KPRINT_CACHE_DIR",
        if expanded {
          project.path().join("cache")
        } else {
          "invalid-relative-path".into()
        },
      )
      .args(args)
      .output()
      .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert_eq!(help.matches("Usage: kprint").count(), 1);
    assert_choices(&help);
    assert!(!help.contains("Latest version:"));
    if !expanded {
      assert!(!help.contains("Plugin documentation:"));
      assert!(help.contains("--help=all"));
      continue;
    }
    let (_, links) = help.split_once("Plugin documentation:").expect("missing plugin links");
    assert!(
      links
        .lines()
        .any(|line| line.split_whitespace().next() == Some("test-plugin") && line.contains("https://")),
      "{help}"
    );
  }

  let other = project.path().join("other");
  std::fs::create_dir(&other).unwrap();
  std::fs::write(other.join("kprint.json"), r#"{"plugins":[]}"#).unwrap();
  let output = cli()
    .current_dir(other)
    .env("KPRINT_CACHE_DIR", project.path().join("cache"))
    .args(["--config", "../kprint.json", "--help=all"])
    .output()
    .unwrap();
  assert!(output.status.success(), "{output:?}");
  assert!(String::from_utf8_lossy(&output.stdout).contains("test-plugin"));
}

#[test]
fn version_does_not_mask_invalid_arguments() {
  for args in [["--version", "--definitely-invalid"], ["--unknown", "-V"], ["fmt", "--version"]] {
    let output = cli().args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(10), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
  }
}

fn assert_choices(help: &str) {
  let text = help.split_whitespace().collect::<Vec<_>>().join(" ");
  assert!(text.contains("KPRINT_CONFIG_DISCOVERY"));
  assert!(text.contains("true, false, global, ignore-descendants"), "{text}");
  assert!(text.contains("config, plugins, all"), "{text}");
}

#[test]
fn formatting_help_has_focused_and_expanded_views() {
  let help = |flag: &str| {
    let output = cli().env("KPRINT_CACHE_DIR", "invalid-relative-path").args(["fmt", flag]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
  };
  let basic = help("--help");
  assert!(basic.contains("Examples:") && basic.contains("--help=files"));
  assert!(!basic.contains("--includes-override"));
  let files = help("--help=files");
  assert!(files.contains("--includes-override") && !files.contains("--diff-format"));
  let all = help("--help=all");
  assert!(all.contains("--includes-override") && all.contains("--skip-stable-format"));
}

#[test]
fn builtin_exec_links_to_the_kprint_guide() {
  let project = tempfile::tempdir().unwrap();
  let config = r#"[[exec.commands]]
command = ["rustfmt", "--edition", "2024", "--emit", "stdout"]
exts = ["rs"]
"#;
  #[allow(clippy::disallowed_methods, reason = "The executable reads its configuration from a real project directory")]
  std::fs::write(project.path().join("kprint.toml"), config).unwrap();
  let output = cli()
    .current_dir(project.path())
    .env("KPRINT_CACHE_DIR", project.path().join("cache"))
    .arg("--help=all")
    .output()
    .unwrap();
  assert!(output.status.success(), "{output:?}");
  let help = String::from_utf8(output.stdout).unwrap();
  assert!(
    help
      .lines()
      .any(|line| line.split_whitespace().eq(["exec", "https://dprint.kjanat.dev/plugins/exec/"])),
    "{help}"
  );
}

#[test]
#[allow(clippy::disallowed_methods, reason = "The test keeps a real child process stdin pipe open")]
fn conflicting_install_flags_exit_with_stdin_still_open() {
  use std::process::Stdio;
  use std::time::Duration;
  use std::time::Instant;

  let mut child = cli()
    .args(["install", "--global", "--config-discovery=false", "-c"])
    .stdin(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  let writer = child.stdin.take().unwrap();
  let deadline = Instant::now() + Duration::from_secs(10);
  while child.try_wait().unwrap().is_none() {
    if Instant::now() >= deadline {
      let _ = child.kill();
      let _ = child.wait();
      panic!("conflicting flags blocked while stdin was open");
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  let output = child.wait_with_output().unwrap();
  drop(writer);
  assert_eq!(output.status.code(), Some(10), "{output:?}");
  assert!(
    String::from_utf8_lossy(&output.stderr).contains("--global conflicts with --config-discovery"),
    "{output:?}"
  );
}

// XDG_CACHE_HOME isolates the worker lock as well as the plugin cache.
#[cfg(target_os = "linux")]
#[test]
#[allow(clippy::disallowed_methods, reason = "Exercise actual cross-process locks and the on-disk cache")]
fn detached_compile_obeys_ci_and_excludes_concurrent_launches() {
  use std::fs;
  use std::time::Duration;
  use std::time::Instant;
  let project = tempfile::tempdir().unwrap();
  let root = project.path();
  fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../test-plugin/test_plugin.wasm"), root.join("test.wasm")).unwrap();
  fs::write(root.join("kprint.json"), r#"{"plugins":["./test.wasm"]}"#).unwrap();
  fs::write(root.join("test.txt"), "text_formatted").unwrap();
  let mut command = cli();
  command
    .current_dir(root)
    .env("CI", "true")
    .env("KPRINT_CACHE_DIR", root.join("cache"))
    .env("XDG_CACHE_HOME", root)
    .env_remove("KPRINT_WASM_FORMAT_ENGINE")
    .env_remove("KPRINT_WASM_BACKGROUND_COMPILE")
    .env("KPRINT_MAX_PLUGIN_COMPILES", "0")
    .args(["check", "--incremental=false", "--log-level=debug", "test.txt"]);
  let run = |cmd: &mut Command| {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
  };
  assert!(!run(&mut command).contains("Requesting background compilation"));
  command.env("KPRINT_WASM_BACKGROUND_COMPILE", "1").env("KPRINT_MAX_PLUGIN_COMPILES", "1");
  fs::create_dir_all(root.join("kprint")).unwrap();
  let guard = fs::File::create(root.join("kprint/warm-launch.lock")).unwrap();
  guard.try_lock().unwrap();
  assert!(run(&mut command).contains("Skipping background Wasm compilation"));
  drop(guard);
  assert!(run(&mut command).contains("Requesting background compilation"));
  // Polling must neither launch another worker nor repair a broken artifact in the foreground.
  command.env("KPRINT_WASM_BACKGROUND_COMPILE", "0").env("KPRINT_MAX_PLUGIN_COMPILES", "0");
  let start = Instant::now();
  while !run(&mut command).contains("test-plugin (Native)") {
    assert!(start.elapsed() < Duration::from_secs(60), "detached compiler did not populate the cache");
    std::thread::sleep(Duration::from_millis(100));
  }
}

#[test]
#[allow(clippy::disallowed_methods, reason = "Check cache reuse by independent CLI processes")]
fn repeated_full_ci_checks_use_a_spare_slot_without_a_detached_worker() {
  use std::fs;
  let project = tempfile::tempdir().unwrap();
  let root = project.path();
  fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../test-plugin/test_plugin.wasm"), root.join("test.wasm")).unwrap();
  fs::write(root.join("kprint.json"), r#"{"plugins":["./test.wasm"]}"#).unwrap();
  // Below the single-run compile threshold for the test plugin.
  fs::write(root.join("test.txt"), format!("{}_formatted", "a".repeat(100 * 1024))).unwrap();
  let run = |limit: &str| {
    let output = cli()
      .current_dir(root)
      .env("CI", "true")
      .env("KPRINT_CACHE_DIR", root.join("cache"))
      .env_remove("KPRINT_WASM_FORMAT_ENGINE")
      .env_remove("KPRINT_WASM_BACKGROUND_COMPILE")
      .env("KPRINT_MAX_PLUGIN_COMPILES", limit)
      .args(["check", "--incremental=false", "--log-level=debug", "test.txt"])
      .output()
      .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(!log.contains("Requesting background compilation"), "{log}");
    log
  };
  assert!(run("1").contains("test-plugin (Interpreter)"));
  // Fix the sample so slow debug builds and fast release builds make
  // the same choice. One run saves ~137 ms and compilation costs ~270 ms.
  fn seed_rate(dir: &std::path::Path) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
      let path = entry.unwrap().path();
      if path.is_dir() {
        seed_rate(&path)
      } else if path.to_string_lossy().ends_with(".rate.json") {
        fs::write(path, r#"{"bytes":102400,"nanos":163840000}"#).unwrap();
        true
      } else {
        false
      }
    })
  }
  assert!(seed_rate(&root.join("cache")));
  assert!(run("0").contains("test-plugin (Interpreter)"));
  assert!(seed_rate(&root.join("cache")));
  let repeated = run("1");
  assert!(repeated.contains("test-plugin (Native)"), "{repeated}");
  assert!(run("0").contains("test-plugin (Native)"));
}
