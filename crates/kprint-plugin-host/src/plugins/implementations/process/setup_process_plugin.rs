use anyhow::Result;
use anyhow::bail;
use kprint_platform::editor_policy::authorize_process_plugin;
use kprint_plugin_types::PluginInfo;
use kprint_process_plugin::ProcessPluginCommunicator;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::time::Duration;

use crate::environment::PluginEnvironment as Environment;
use crate::plugins::implementations::NoRetrySetupError;
use crate::plugins::implementations::SetupPluginResult;
use crate::utils::PathSource;
use crate::utils::extract_zip;
use crate::utils::fetch_file_or_url_bytes;
use crate::utils::fs::get_atomic_path;
use crate::utils::get_sha256_checksum;
use crate::utils::resolve_url_or_file_path_to_path_source;
use crate::utils::verify_sha256_checksum;

pub(crate) fn reject_external_exec(name: &str) -> Result<()> {
  if name == kprint_config::exec::legacy::PLUGIN_NAME {
    return Err(
      NoRetrySetupError("External exec plugins are no longer supported. Configure the built-in exec formatter or use \"exec\" in plugins.".into()).into(),
    );
  }
  Ok(())
}

fn get_plugin_executable_file_name(plugin_name: &str) -> String {
  if cfg!(target_os = "windows") {
    format!("{}.exe", plugin_name)
  } else {
    plugin_name.to_string()
  }
}

/// Takes a url or file path and extracts the plugin into `dest_dir_path`.
/// Returns the executable file path once complete.
/// If `pre_resolved_tarball` is provided (npm-installed process plugins), the
/// full per-platform tarball is extracted into the destination directory so
/// the executable can sit alongside any sibling files it ships. Otherwise
/// the reference inside `plugin_file_bytes` is fetched as a zip and
/// extracted. Both paths stage the extract in a sibling temp dir and rename
/// into place so a crash mid-extract can't leave a half-populated cache.
pub async fn setup_process_plugin<TEnvironment: Environment>(
  url_or_file_path: &PathSource,
  plugin_file_bytes: &[u8],
  pre_resolved_tarball: Option<crate::plugins::npm_resolution::PreResolvedProcessPluginTarball>,
  dest_dir_path: &Path,
  environment: &TEnvironment,
) -> Result<SetupPluginResult> {
  if let Some(tarball) = pre_resolved_tarball {
    reject_external_exec(&tarball.name)?;
    authorize_process_artifact(url_or_file_path, plugin_file_bytes, &tarball.tarball_bytes).await?;
    let result = setup_from_tarball(
      dest_dir_path,
      tarball.name,
      tarball.version,
      tarball.tarball_bytes,
      &tarball.executable_sub_path,
      environment,
    )
    .await;
    return match result {
      Ok(result) => Ok(result),
      Err(err) => {
        log_debug!(environment, "Failed setting up process plugin. {:#}", err);
        environment.try_remove_dir_all(dest_dir_path);
        Err(err)
      }
    };
  }

  let plugin_zip_bytes = get_plugin_zip_bytes(url_or_file_path, plugin_file_bytes, environment).await?;
  authorize_process_artifact(url_or_file_path, plugin_file_bytes, &plugin_zip_bytes.zip_bytes).await?;

  let result = setup_from_zip(
    dest_dir_path,
    plugin_zip_bytes.name,
    plugin_zip_bytes.version,
    &plugin_zip_bytes.zip_bytes,
    environment,
  )
  .await;

  match result {
    Ok(result) => Ok(result),
    Err(err) => {
      log_debug!(environment, "Failed setting up process plugin. {:#}", err);
      // failed, so delete the dir if it exists
      environment.try_remove_dir_all(dest_dir_path);
      Err(err)
    }
  }
}

async fn authorize_process_artifact(source: &PathSource, manifest: &[u8], archive: &[u8]) -> Result<()> {
  if kprint_platform::editor_policy::EditorPolicy::current().is_some() {
    let manifest = get_sha256_checksum(manifest);
    let archive = get_sha256_checksum(archive);
    let artifact = get_sha256_checksum(format!("{manifest}:{archive}").as_bytes());
    authorize_process_plugin(&source.display(), &artifact).await?;
  }
  Ok(())
}

async fn setup_from_zip<TEnvironment: Environment>(
  plugin_cache_dir_path: &Path,
  plugin_name: String,
  plugin_version: String,
  zip_bytes: &[u8],
  environment: &TEnvironment,
) -> Result<SetupPluginResult> {
  // stage the extract in a sibling temp dir so a crash mid-extract can't
  // leave the destination half-populated for a future run to mistake as
  // "already set up". Caller's fs_lock prevents a competing setup against
  // the same source.
  let temp_dir = get_atomic_path(environment, plugin_cache_dir_path);
  environment.mk_dir_all(&temp_dir)?;
  if let Err(err) = extract_zip(&format!("Extracting zip for {}", plugin_name), zip_bytes, &temp_dir, environment) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err);
  }
  let executable_sub_path = get_plugin_executable_file_name(&plugin_name);
  let temp_executable = temp_dir.join(&executable_sub_path);
  if !environment.path_exists(&temp_executable) {
    environment.try_remove_dir_all(&temp_dir);
    bail!("Plugin zip file did not contain required executable at: {}", temp_executable.display(),);
  }
  // remove any existing directory before moving the staged extract into place.
  // surface a removal failure directly — otherwise the rename below fails with
  // a confusing "directory not empty" error that hides the real cause.
  if let Err(err) = environment.remove_dir_all(plugin_cache_dir_path) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err.into());
  }
  if let Err(err) = environment.rename(&temp_dir, plugin_cache_dir_path) {
    environment.try_remove_dir_all(&temp_dir);
    return Err(err.into());
  }

  let plugin_executable_file_path = plugin_cache_dir_path.join(&executable_sub_path);
  let mut result = start_communicator_and_collect_info(plugin_executable_file_path, executable_sub_path, plugin_version, plugin_name, environment).await?;
  result.archive_checksum = Some(crate::utils::get_sha256_checksum(zip_bytes));
  Ok(result)
}

/// Extracts a per-platform npm tarball into the plugin cache directory. The
/// tarball is fully unpacked (wrapper directory stripped, file modes
/// preserved) so the executable can reference siblings that ship in the
/// same package. `executable_sub_path` is the binary's path inside the
/// tarball's top-level wrapper — i.e. the same string the plugin.json
/// reference carries after the version.
async fn setup_from_tarball<TEnvironment: Environment>(
  plugin_cache_dir_path: &Path,
  plugin_name: String,
  plugin_version: String,
  tarball_bytes: Vec<u8>,
  executable_sub_path: &str,
  environment: &TEnvironment,
) -> Result<SetupPluginResult> {
  let archive_checksum = crate::utils::get_sha256_checksum(&tarball_bytes);
  let executable_path = plugin_cache_dir_path.join(executable_sub_path);
  let extract_env = environment.clone();
  let extract_dest = plugin_cache_dir_path.to_path_buf();
  // tarball decompression + file I/O blocks; keep it off the runtime thread.
  kprint_platform::utils::extract_npm_tarball(tarball_bytes, extract_dest, extract_env, kprint_platform::utils::NpmExtractionMode::Replace).await?;

  if !environment.path_exists(&executable_path) {
    bail!(
      "Tarball for {} did not contain the executable at the path given by the plugin.json reference ({}).",
      plugin_name,
      executable_sub_path,
    );
  }
  let mut result = start_communicator_and_collect_info(executable_path, executable_sub_path.to_string(), plugin_version, plugin_name, environment).await?;
  result.archive_checksum = Some(archive_checksum);
  Ok(result)
}

/// Process plugins report their plugin info within milliseconds of starting,
/// so one that hasn't after this long is stuck.
const PLUGIN_INFO_TIMEOUT: Duration = Duration::from_secs(20);
const PLUGIN_INFO_ATTEMPTS: usize = 2;

pub(crate) async fn start_communicator_and_collect_info<TEnvironment: Environment>(
  plugin_executable_file_path: PathBuf,
  executable_sub_path: String,
  plugin_version: String,
  plugin_name: String,
  environment: &TEnvironment,
) -> Result<SetupPluginResult> {
  reject_external_exec(&plugin_name)?;
  let executable_path = super::get_test_safe_executable_path(&plugin_version, plugin_executable_file_path.clone(), environment);
  let mut failures: Vec<String> = Vec::new();
  for attempt in 1..=PLUGIN_INFO_ATTEMPTS {
    // the plugin process is killed when this future is dropped, so a stuck
    // process doesn't outlive the attempt
    let failure = match tokio::time::timeout(PLUGIN_INFO_TIMEOUT, collect_plugin_info(&executable_path, &plugin_name, environment)).await {
      Ok(Ok(plugin_info)) => {
        reject_external_exec(&plugin_info.name)?;
        return Ok(SetupPluginResult {
          plugin_info,
          file_path: plugin_executable_file_path,
          executable_sub_path: Some(executable_sub_path),
          archive_checksum: None,
        });
      }
      Ok(Err(err)) => format!("{:#}", err),
      Err(_) => format!("it didn't report its plugin info within {}s, so it was killed", PLUGIN_INFO_TIMEOUT.as_secs()),
    };
    if attempt < PLUGIN_INFO_ATTEMPTS {
      log_warn!(
        environment,
        "Starting {} failed: {}. Retrying (attempt {} of {}).",
        plugin_name,
        failure.trim_end_matches('.'),
        attempt + 1,
        PLUGIN_INFO_ATTEMPTS,
      );
    }
    failures.push(failure);
  }
  // keep the message as is when it failed the same way each time
  failures.dedup();
  let message = if failures.len() == 1 {
    failures.remove(0)
  } else {
    format!(
      "Failed starting {} after {} attempts:\n{}",
      plugin_name,
      PLUGIN_INFO_ATTEMPTS,
      failures
        .iter()
        .enumerate()
        .map(|(i, failure)| format!("  {}. {}", i + 1, failure))
        .collect::<Vec<_>>()
        .join("\n")
    )
  };
  Err(NoRetrySetupError(message).into())
}

async fn collect_plugin_info<TEnvironment: Environment>(executable_path: &Path, plugin_name: &str, environment: &TEnvironment) -> Result<PluginInfo> {
  let communicator = ProcessPluginCommunicator::new_with_init(executable_path, {
    let environment = environment.clone();
    let plugin_name = plugin_name.to_string();
    move |error_message| {
      // consider messages from process plugins as warnings
      if environment.log_level().is_warn() {
        environment.log_stderr_with_context(&error_message, &plugin_name);
      }
    }
  })
  .await?;
  let plugin_info = communicator.plugin_info().await?;
  communicator.shutdown().await;
  Ok(plugin_info)
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcessPluginFile {
  pub schema_version: u32,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub config_key: Option<String>,
  pub name: String,
  pub version: String,
  #[serde(rename = "linux-x86_64")]
  pub linux_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-x86_64-musl")]
  pub linux_x86_64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-aarch64")]
  pub linux_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-aarch64-musl")]
  pub linux_aarch64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-riscv64")]
  pub linux_riscv64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-riscv64-musl")]
  pub linux_riscv64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-loongarch64")]
  pub linux_loongarch64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-loongarch64-musl")]
  pub linux_loongarch64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "linux-powerpc64")]
  pub linux_powerpc64: Option<ProcessPluginPath>,
  #[serde(rename = "linux-powerpc64-musl")]
  pub linux_powerpc64_musl: Option<ProcessPluginPath>,
  #[serde(rename = "android-x86_64")]
  pub android_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "android-aarch64")]
  pub android_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "freebsd-x86_64")]
  pub freebsd_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "darwin-x86_64")]
  pub darwin_x86_64: Option<ProcessPluginPath>,
  #[serde(rename = "darwin-aarch64")]
  pub darwin_aarch64: Option<ProcessPluginPath>,
  #[serde(rename = "windows-x86_64")]
  pub windows_x64_64: Option<ProcessPluginPath>,
  #[serde(rename = "windows-aarch64")]
  pub windows_aarch64: Option<ProcessPluginPath>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProcessPluginPath {
  pub reference: String,
  pub checksum: String,
}

impl ProcessPluginFile {
  /// Only the manifest is available before installation. Prefer an explicit
  /// key, otherwise follow the usual dprint-plugin-foo-bar -> fooBar spelling.
  pub(crate) fn check_editor_policy(&self) -> Result<()> {
    crate::plugins::ExcludedProcessPlugin::check(|| {
      self.config_key.clone().unwrap_or_else(|| {
        let name = self.name.strip_prefix("dprint-plugin-").unwrap_or(&self.name);
        let mut words = name.split(['-', '_']);
        let mut key = words.next().unwrap_or_default().to_string();
        for word in words {
          let mut chars = word.chars();
          if let Some(first) = chars.next() {
            key.extend(first.to_uppercase());
            key.push_str(chars.as_str());
          }
        }
        key
      })
    })
  }
}

struct ProcessPluginZipBytes {
  name: String,
  version: String,
  zip_bytes: Vec<u8>,
}

async fn get_plugin_zip_bytes<TEnvironment: Environment>(
  url_or_file_path: &PathSource,
  plugin_file_bytes: &[u8],
  environment: &TEnvironment,
) -> Result<ProcessPluginZipBytes> {
  let plugin_file = parse_process_plugin_file(plugin_file_bytes)?;
  reject_external_exec(&plugin_file.name)?;
  plugin_file.check_editor_policy()?;
  let plugin_path = get_os_path(&plugin_file, environment)?;
  let plugin_zip_path = resolve_url_or_file_path_to_path_source(&plugin_path.reference, &url_or_file_path.parent(), environment)?;
  let plugin_zip_bytes = fetch_file_or_url_bytes(&plugin_zip_path, environment).await?;
  if let Err(err) = verify_sha256_checksum(&plugin_zip_bytes, &plugin_path.checksum) {
    bail!(
      concat!(
        "Invalid checksum found within process plugin's manifest file for '{}'. This is likely a ",
        "bug in the process plugin. Please report it.\n\n{:#}",
      ),
      plugin_path.reference,
      err,
    )
  }

  Ok(ProcessPluginZipBytes {
    name: plugin_file.name,
    version: plugin_file.version,
    zip_bytes: plugin_zip_bytes,
  })
}

pub fn parse_process_plugin_file(bytes: &[u8]) -> Result<ProcessPluginFile> {
  let plugin_file: Value = match serde_json::from_slice(bytes) {
    Ok(plugin_file) => plugin_file,
    Err(err) => bail!(
      "Error deserializing plugin file: {}\n\nThis might mean you're using an old version of kprint.",
      err
    ),
  };

  verify_plugin_file(&plugin_file)?;

  Ok(serde_json::value::from_value(plugin_file)?)
}

fn verify_plugin_file(plugin_file: &Value) -> Result<()> {
  let schema_version = plugin_file.as_object().and_then(|o| o.get("schemaVersion")).and_then(|v| v.as_u64());
  if schema_version != Some(2) {
    bail!(
      "Expected schema version 2, but found {}. This may indicate you need to upgrade your CLI version or plugin.",
      schema_version.map(|v| v.to_string()).unwrap_or_else(|| "no property".to_string())
    );
  }

  let kind = plugin_file.as_object().and_then(|o| o.get("kind")).and_then(|v| v.as_str());

  if let Some(kind) = kind
    && kind != "process"
  {
    bail!("Unsupported plugin kind: {kind}\nOnly process plugins are supported by this version of kprint. Please upgrade your CLI.");
  }

  Ok(())
}

pub fn get_os_path<'a>(plugin_file: &'a ProcessPluginFile, environment: &impl Environment) -> Result<&'a ProcessPluginPath> {
  let arch = environment.cpu_arch();
  let os = environment.os();
  let path = match os.as_str() {
    "linux" => match arch.as_str() {
      "x86_64" => plugin_file.linux_x86_64.as_ref(),
      "aarch64" => plugin_file.linux_aarch64.as_ref().or(plugin_file.linux_x86_64.as_ref()),
      "riscv64" => plugin_file.linux_riscv64.as_ref(),
      "loongarch64" => plugin_file.linux_loongarch64.as_ref(),
      "powerpc64" => plugin_file.linux_powerpc64.as_ref(),
      _ => None,
    },
    "linux-musl" => match arch.as_str() {
      "x86_64" => plugin_file.linux_x86_64_musl.as_ref(),
      "aarch64" => plugin_file.linux_aarch64_musl.as_ref().or(plugin_file.linux_x86_64_musl.as_ref()),
      "riscv64" => plugin_file.linux_riscv64_musl.as_ref(),
      "loongarch64" => plugin_file.linux_loongarch64_musl.as_ref(),
      "powerpc64" => plugin_file.linux_powerpc64_musl.as_ref(),
      _ => None,
    },
    // android (Termux) uses bionic libc, so it's neither linux nor linux-musl
    "android" => match arch.as_str() {
      "x86_64" => plugin_file.android_x86_64.as_ref(),
      "aarch64" => plugin_file.android_aarch64.as_ref().or(plugin_file.android_x86_64.as_ref()),
      _ => None,
    },
    "freebsd" => match arch.as_str() {
      "x86_64" => plugin_file.freebsd_x86_64.as_ref(),
      _ => None,
    },
    "macos" => match arch.as_str() {
      "x86_64" => plugin_file.darwin_x86_64.as_ref(),
      "aarch64" => plugin_file.darwin_aarch64.as_ref().or(plugin_file.darwin_x86_64.as_ref()),
      _ => None,
    },
    "windows" => match arch.as_str() {
      "x86_64" => plugin_file.windows_x64_64.as_ref(),
      "aarch64" => plugin_file.windows_aarch64.as_ref().or(plugin_file.windows_x64_64.as_ref()),
      _ => None,
    },
    _ => bail!("Unsupported operating system: {}", os),
  };

  match path {
    Some(path) => Ok(path),
    None => {
      log_debug!(environment, "Plugin File -- {:#?}", plugin_file);
      bail!("Unsupported CPU architecture: {} ({})", arch, os)
    }
  }
}

#[cfg(test)]
mod test {
  use super::*;

  #[tokio::test]
  async fn rejects_external_exec_before_downloading_its_archive() {
    let environment = crate::environment::TestEnvironment::new();
    let manifest = crate::test_helpers::TestProcessPluginFileBuilder::default().name("dprint-plugin-exec").build();
    for source in [
      PathSource::new_remote("https://self-hosted.example.com/exec.json".parse().unwrap()),
      PathSource::new_local(crate::environment::CanonicalizedPathBuf::new_for_testing("/exec.json")),
    ] {
      let error = setup_process_plugin(&source, manifest.text().as_bytes(), None, Path::new("/cache/external-exec"), &environment)
        .await
        .err()
        .unwrap();
      assert!(error.downcast_ref::<NoRetrySetupError>().is_some());
      assert!(error.to_string().contains("External exec plugins are no longer supported"));
    }
    assert!(environment.take_stderr_messages().is_empty());
  }

  #[tokio::test]
  async fn rejects_external_exec_tarballs_and_cached_executables_before_starting() {
    let environment = crate::environment::TestEnvironment::new();
    let source = PathSource::new_remote("https://self-hosted.example.com/exec.json".parse().unwrap());
    let error = setup_process_plugin(
      &source,
      b"",
      Some(crate::plugins::npm_resolution::PreResolvedProcessPluginTarball {
        name: "dprint-plugin-exec".into(),
        version: "0.8.0".into(),
        tarball_bytes: vec![],
        executable_sub_path: "exec".into(),
      }),
      Path::new("/cache/external-exec"),
      &environment,
    )
    .await
    .err()
    .unwrap();
    assert!(error.downcast_ref::<NoRetrySetupError>().is_some());
    let error = start_communicator_and_collect_info(
      PathBuf::from("/missing-exec"),
      "exec".into(),
      "0.8.0".into(),
      "dprint-plugin-exec".into(),
      &environment,
    )
    .await
    .err()
    .unwrap();
    assert!(error.downcast_ref::<NoRetrySetupError>().is_some());
    assert!(environment.take_stderr_messages().is_empty());
  }

  #[test]
  fn rejects_an_exec_identity_reported_after_startup() {
    use crate::environment::FileSystemEnvironment;
    use crate::environment::RealEnvironment;
    RealEnvironment::run_test_with_real_env(|environment| {
      Box::pin(async move {
        let root = tempfile::tempdir().unwrap();
        let executable = root.path().join(if cfg!(windows) { "test-reports-exec.exe" } else { "test-reports-exec" });
        let source = &*kprint_test_support::test_helpers::TEST_PROCESS_PLUGIN_PATH;
        // Only a child opens the copied executable for writing on Unix, so
        // concurrent test process spawns cannot inherit a writable descriptor.
        #[cfg(unix)]
        assert!(
          std::process::Command::new("cp")
            .arg("--")
            .arg(source)
            .arg(&executable)
            .status()
            .unwrap()
            .success()
        );
        #[cfg(windows)]
        {
          use sys_traits::FsCopy;
          sys_traits::impls::RealSys.fs_copy(source, &executable).unwrap();
        }
        let marker = executable.with_extension("started");
        assert!(!environment.path_exists(&marker));
        let error = start_communicator_and_collect_info(executable, "test-reports-exec".into(), "0.1.0".into(), "another-plugin".into(), &environment)
          .await
          .err()
          .unwrap();
        assert!(error.downcast_ref::<NoRetrySetupError>().is_some(), "{error:#}");
        assert!(error.to_string().contains("External exec plugins are no longer supported"));
        assert_eq!(environment.read_file_bytes(marker).unwrap(), b"started");
      })
    });
  }

  #[test]
  fn selects_freebsd_process_plugin() {
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("freebsd");
    environment.set_cpu_arch("x86_64");
    let plugin_file = parse_process_plugin_file(
      br#"{
      "schemaVersion": 2,
      "name": "test",
      "version": "1.0.0",
      "linux-x86_64": { "reference": "linux.zip", "checksum": "linux" },
      "freebsd-x86_64": { "reference": "freebsd.zip", "checksum": "freebsd" }
    }"#,
    )
    .unwrap();
    let path = get_os_path(&plugin_file, &environment).unwrap();
    assert_eq!(path.reference, "freebsd.zip");
    assert_eq!(path.checksum, "freebsd");

    environment.set_cpu_arch("aarch64");
    assert!(get_os_path(&plugin_file, &environment).is_err());
  }

  #[test]
  fn freebsd_does_not_fall_back_to_linux_process_plugin() {
    let environment = crate::environment::TestEnvironment::new();
    environment.set_os("freebsd");
    environment.set_cpu_arch("x86_64");
    let plugin_file = parse_process_plugin_file(
      br#"{
      "schemaVersion": 2,
      "name": "test",
      "version": "1.0.0",
      "linux-x86_64": { "reference": "linux.zip", "checksum": "linux" }
    }"#,
    )
    .unwrap();
    assert_eq!(
      get_os_path(&plugin_file, &environment).unwrap_err().to_string(),
      "Unsupported CPU architecture: x86_64 (freebsd)"
    );
  }

  #[test]
  fn ensure_only_process_kind_allowed() {
    assert!(verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2, "kind": "process" }"#.as_bytes()).unwrap()).is_ok(),);
    assert!(verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2 }"#.as_bytes()).unwrap()).is_ok(),);
    assert_eq!(
      verify_plugin_file(&serde_json::from_slice(r#"{ "schemaVersion": 2, "kind": "other" }"#.as_bytes()).unwrap())
        .err()
        .unwrap()
        .to_string(),
      "Unsupported plugin kind: other\nOnly process plugins are supported by this version of kprint. Please upgrade your CLI.",
    );
  }
}
