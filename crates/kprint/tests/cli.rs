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
  let version = env!("CARGO_PKG_VERSION").trim_end_matches("-kjanat");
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
  assert!(help.contains("KPRINT_CONFIG_DISCOVERY"));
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
fn discovery_uses_the_canonical_name_before_the_legacy_fallback() {
  let mut cmd = cli();
  cmd
    .args(["fmt", "--stdin", "ts", "-c", "./missing-kprint-test-config.toml"])
    .env("DPRINT_CONFIG_DISCOVERY", "invalid");
  let legacy = cmd.output().unwrap();
  assert_eq!(legacy.status.code(), Some(10), "{legacy:?}");
  let message = String::from_utf8(legacy.stderr).unwrap();
  assert!(message.contains("--config-discovery") && !message.contains("DPRINT_"));
  let preferred = cmd.env("KPRINT_CONFIG_DISCOVERY", "false").output().unwrap();
  assert_eq!(preferred.status.code(), Some(11), "{preferred:?}");
}

#[test]
#[allow(clippy::disallowed_methods, reason = "The child process needs a real project and Wasm file on disk")]
fn root_help_includes_configured_plugin_links() {
  let project = tempfile::tempdir().unwrap();
  std::fs::copy(
    concat!(env!("CARGO_MANIFEST_DIR"), "/../test-plugin/test_plugin.wasm"),
    project.path().join("test.wasm"),
  )
  .unwrap();
  std::fs::write(project.path().join("kprint.json"), r#"{"plugins":["./test.wasm"]}"#).unwrap();
  for args in [vec![], vec!["--help"], vec!["-h"], vec!["help"]] {
    let output = cli()
      .current_dir(project.path())
      .env("HTTPS_PROXY", "http://127.0.0.1:1")
      .env("NO_PROXY", "")
      .env("KPRINT_CACHE_DIR", project.path().join("cache"))
      .args(args)
      .output()
      .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert_eq!(help.matches("Usage: kprint").count(), 1);
    let (_, links) = help.split_once("PLUGINS HELP:").expect("missing plugin links");
    assert!(
      links
        .lines()
        .any(|line| line.split_whitespace().next() == Some("test-plugin") && line.contains("https://")),
      "{help}"
    );
  }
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
