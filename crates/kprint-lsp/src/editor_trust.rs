use std::sync::Arc;

use anyhow::Result;
use kprint_async_runtime::async_trait;
use kprint_config::resolution::resolve_global_config_dir_path;
use kprint_host_api::editor_policy::EditorApprovalRequired;
use kprint_host_api::editor_policy::EditorAuthorizer;
use kprint_host_api::editor_policy::EditorOperation;
use kprint_host_api::editor_policy::EditorPolicy;
use kprint_platform::environment::HostEnvironment;
use serde::Deserialize;
use url::Url;

const DEFAULT_TRUSTED_DOMAINS: [&str; 4] = ["registry.npmjs.org", "plugins.dprint.dev", "github.com", "githubusercontent.com"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditorAccess {
  Legacy,
  Assistance,
  Standalone,
  Formatting,
}

#[derive(Deserialize)]
struct SettingsFile {
  #[serde(default)]
  editor: EditorSettings,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct EditorSettings {
  // Omitted keys preserve the defaults of the requesting editor protocol.
  trusted_domains: Option<Vec<String>>,
  allow_process_plugins: Option<bool>,
  pub require_workspace: bool,
}

impl EditorSettings {
  pub(crate) fn load(environment: &impl HostEnvironment) -> Arc<Self> {
    let Some(dir) = resolve_global_config_dir_path(environment) else {
      return Arc::default();
    };
    let path = dir.join("settings.json");
    let result = environment.maybe_read_file(&path).map_err(anyhow::Error::from).and_then(|text| {
      let Some(text) = text else { return Ok(Self::default()) };
      let mut settings = jsonc_parser::parse_to_serde_value::<SettingsFile>(&text, &Default::default())?.editor;
      if let Some(domains) = &mut settings.trusted_domains {
        *domains = domains
          .iter()
          .filter_map(|domain| normalize_domain(domain))
          .chain(DEFAULT_TRUSTED_DOMAINS.map(String::from))
          .collect();
      }
      Ok(settings)
    });
    Arc::new(result.unwrap_or_else(|err| {
      log_warn!(
        environment,
        "Could not read {}. Disabling editor processes and downloads. {:#}",
        path.display(),
        err
      );
      Self {
        trusted_domains: Some(Vec::new()),
        allow_process_plugins: Some(false),
        require_workspace: true,
      }
    }))
  }

  pub(crate) fn policy(self: &Arc<Self>, access: EditorAccess) -> EditorPolicy {
    EditorPolicy::new(Arc::new(EditorTrust {
      settings: self.clone(),
      access,
    }))
  }
}

struct EditorTrust {
  settings: Arc<EditorSettings>,
  access: EditorAccess,
}

impl EditorTrust {
  fn allows_processes(&self) -> bool {
    match self.access {
      EditorAccess::Legacy => self.settings.allow_process_plugins.unwrap_or(false),
      EditorAccess::Formatting => self.settings.allow_process_plugins.unwrap_or(true),
      EditorAccess::Standalone | EditorAccess::Assistance => false,
    }
  }

  fn allow_global_exec(&self, is_global: bool) -> bool {
    self.access == EditorAccess::Standalone && is_global && self.settings.allow_process_plugins.unwrap_or(true)
  }

  fn approval(&self, operation: EditorOperation<'_>) -> Option<Approval> {
    match operation {
      EditorOperation::Download(url) => {
        if self.settings.trusted_domains.is_none() && self.access != EditorAccess::Legacy {
          return None;
        }
        if url.scheme() == "https"
          && url.host_str().is_some_and(|host| {
            let host = host.trim_end_matches('.');
            let matches = |domain: &str| {
              host == domain
                || host
                  .strip_suffix(domain)
                  .is_some_and(|prefix| prefix.ends_with('.') && domain.parse::<std::net::IpAddr>().is_err())
            };
            match &self.settings.trusted_domains {
              Some(domains) => domains.iter().any(|domain| matches(domain)),
              None => DEFAULT_TRUSTED_DOMAINS.into_iter().any(matches),
            }
          })
        {
          return None;
        }
        let mut visible_url = url.clone();
        let _ = visible_url.set_username("");
        let _ = visible_url.set_password(None);
        visible_url.set_query(None);
        visible_url.set_fragment(None);
        Some(Approval {
          message: format!("Download of {} is blocked by editor.trustedDomains.", prompt_text(visible_url.as_str())),
        })
      }
      EditorOperation::ProcessPlugin { config, plugin, artifact } => {
        if self.allows_processes() || (plugin == "exec" && artifact == "builtin" && self.allow_global_exec(config.is_global)) {
          return None;
        }
        Some(Approval {
          message: format!(
            "Formatting with {} requires running the unsandboxed process plugin {}.",
            prompt_text(&config.source),
            prompt_text(plugin)
          ),
        })
      }
    }
  }
}

fn normalize_domain(value: &str) -> Option<String> {
  let value = value.trim().trim_end_matches('.');
  let url = Url::parse(&format!("https://{value}/")).ok()?;
  if url.path() == "/" && url.username().is_empty() && url.password().is_none() && url.port().is_none() && url.query().is_none() && url.fragment().is_none() {
    url.host_str().map(str::to_string)
  } else {
    None
  }
}

fn prompt_text(value: &str) -> String {
  let mut escaped = String::from("\"");
  for character in value.chars() {
    if character.is_ascii() && !character.is_ascii_control() && !matches!(character, '"' | '\\' | '`') {
      escaped.push(character);
    } else {
      escaped.extend(character.escape_unicode());
    }
  }
  escaped.push('"');
  escaped
}

struct Approval {
  message: String,
}

#[async_trait(?Send)]
impl EditorAuthorizer for EditorTrust {
  fn skip_denied_process_plugins(&self) -> bool {
    self.access != EditorAccess::Legacy && !self.allows_processes()
  }

  fn skip_builtin_exec(&self, is_global: bool) -> bool {
    self.skip_denied_process_plugins() && !self.allow_global_exec(is_global)
  }

  async fn authorize(&self, operation: EditorOperation<'_>) -> Result<()> {
    match self.approval(operation) {
      Some(approval) => Err(EditorApprovalRequired(format!("{} Check the editor settings in the user's settings.json.", approval.message)).into()),
      None => Ok(()),
    }
  }
}

/// Policy for the schema 5 editor service and editor-info, which cannot request
/// approval over their existing transport.
pub fn legacy_editor_policy(environment: &impl HostEnvironment) -> EditorPolicy {
  EditorSettings::load(environment).policy(EditorAccess::Legacy)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::environment::TestEnvironment;
  use kprint_platform::environment::FileSystemEnvironment;

  #[tokio::test]
  async fn explicit_settings_apply_to_both_protocols_and_check_redirects() {
    use kprint_platform::environment::UrlDownloader;
    let environment = TestEnvironment::new();
    environment.set_env_var("KPRINT_CONFIG_DIR", Some("/user"));
    environment.mk_dir_all("/user").unwrap();
    environment
      .write_file(
        "/user/settings.json",
        r#"{
      // This list also applies to redirect targets.
      "editor": {"trustedDomains":["example.com"], "allowProcessPlugins":false}
    }"#,
      )
      .unwrap();
    let source = "https://cdn.example.com/plugin.wasm";
    let target = "https://elsewhere.test/plugin.wasm";
    environment.add_remote_file_redirect(source, target);
    environment.add_remote_file(target, b"plugin");
    let settings = EditorSettings::load(&environment);
    for access in [EditorAccess::Formatting, EditorAccess::Assistance, EditorAccess::Legacy] {
      let policy = settings.policy(access);
      let url = Url::parse(source).unwrap();
      let result = policy.clone().scope(environment.download_file(&url)).await;
      assert!(result.err().unwrap().is::<EditorApprovalRequired>());
      policy
        .scope(kprint_host_api::editor_policy::authorize_download(
          &Url::parse("https://plugins.dprint.dev/example").unwrap(),
        ))
        .await
        .unwrap();
    }
    assert_eq!(environment.remote_file_download_count(target), 0);
    assert!(settings.policy(EditorAccess::Formatting).skip_denied_process_plugins());
    assert!(settings.policy(EditorAccess::Standalone).skip_builtin_exec());
  }

  #[tokio::test]
  async fn explicit_process_denial_also_blocks_global_exec() {
    use kprint_host_api::editor_policy::ProcessPluginConfiguration;
    use kprint_host_api::editor_policy::authorize_process_plugin;
    let settings = Arc::new(EditorSettings {
      allow_process_plugins: Some(false),
      ..Default::default()
    });
    for access in [
      EditorAccess::Formatting,
      EditorAccess::Standalone,
      EditorAccess::Assistance,
      EditorAccess::Legacy,
    ] {
      let config = ProcessPluginConfiguration {
        is_global: true,
        source: "global".into(),
        fingerprint: String::new(),
      };
      settings
        .policy(access)
        .with_config(config, async {
          assert!(authorize_process_plugin("exec", "builtin").await.is_err());
        })
        .await;
    }
  }

  #[tokio::test]
  async fn blank_config_override_preserves_editor_restrictions() {
    let environment = TestEnvironment::new();
    environment.set_env_var("DPRINT_CONFIG_DIR", Some("/user"));
    environment.mk_dir_all("/user").unwrap();
    environment
      .write_file(
        "/user/settings.json",
        r#"{"editor":{"requireWorkspace":true,"allowProcessPlugins":false,"trustedDomains":["example.com"]}}"#,
      )
      .unwrap();
    for blank in ["", "  "] {
      environment.set_env_var("KPRINT_CONFIG_DIR", Some(blank));
      let settings = EditorSettings::load(&environment);
      assert!(settings.require_workspace);
      assert_eq!(settings.allow_process_plugins, Some(false));
      for (source, allowed) in [("https://example.com/plugin.wasm", true), ("https://elsewhere.test/plugin.wasm", false)] {
        let url = Url::parse(source).unwrap();
        let result = settings
          .policy(EditorAccess::Formatting)
          .scope(kprint_host_api::editor_policy::authorize_download(&url))
          .await;
        assert_eq!(result.is_ok(), allowed);
      }
    }
  }

  #[test]
  fn workspace_setting_is_opt_in_and_invalid_values_warn() {
    let environment = TestEnvironment::new();
    environment.set_env_var("KPRINT_CONFIG_DIR", Some("/user"));
    environment.mk_dir_all("/user").unwrap();
    assert!(!EditorSettings::load(&environment).require_workspace);
    for text in [
      r#"{}"#,
      r#"{"editor":{"allowProcessPlugins":false}}"#,
      r#"{"editor":{"requireWorkspace":false}}"#,
    ] {
      environment.write_file("/user/settings.json", text).unwrap();
      assert!(!EditorSettings::load(&environment).require_workspace);
    }
    assert!(environment.take_stderr_messages().is_empty());
    for text in ["{", r#"{"editor":{"requireWorkspace":"false"}}"#] {
      environment.write_file("/user/settings.json", text).unwrap();
      assert!(EditorSettings::load(&environment).require_workspace);
      assert!(environment.take_stderr_messages().iter().any(|message| message.contains("settings.json")));
    }
  }
}
