use std::cell::Cell;
use std::collections::HashMap;
use std::io::Read;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use deno_terminal::colors;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::resolver::ResolvedSocketAddrs;
use ureq::unversioned::resolver::Resolver;
use ureq::unversioned::transport::Connector;
use ureq::unversioned::transport::DefaultConnector;
use ureq::unversioned::transport::NextTimeout;
use url::Url;

use self::tls::TlsConnector;
use self::unsafe_certs::NoCertificateVerification;

mod cancel;
mod tls;

use super::Logger;
use super::certs::get_root_cert_store;
use crate::environment::DownloadRevision;
use crate::environment::DownloadedFile;
use crate::environment::download_label;
use crate::environment::response_too_large_error;
use kprint_platform::utils::NoProxy;
use kprint_platform::utils::ProgressBarStyle;
use kprint_platform::utils::ProgressReporter;
use kprint_platform::utils::RevisionRoutes;

const MAX_RETRIES: u8 = 3;
const WAITS_BEFORE_RETRY: [Duration; MAX_RETRIES as usize] = [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
enum AgentKind {
  Http,
  Https,
}

trait ProxyProvider {
  fn get_proxy(&self, kind: AgentKind) -> Option<&'static str>;
}

struct RealProxyUrlProvider;

impl ProxyProvider for RealProxyUrlProvider {
  fn get_proxy(&self, kind: AgentKind) -> Option<&'static str> {
    fn read_proxy_env_var(env_var_name: &str) -> Option<String> {
      // too much of a hassle to create a seam for the env var reading
      // and this struct is created before an env is created anyway
      #[allow(clippy::disallowed_methods)]
      std::env::var(env_var_name.to_uppercase())
        .ok()
        .or_else(|| std::env::var(env_var_name.to_lowercase()).ok())
        .filter(|v| !v.is_empty())
    }

    static HTTP_PROXY: OnceLock<Option<String>> = OnceLock::new();
    static HTTPS_PROXY: OnceLock<Option<String>> = OnceLock::new();

    match kind {
      AgentKind::Http => HTTP_PROXY.get_or_init(|| read_proxy_env_var("HTTP_PROXY")).as_deref(),
      AgentKind::Https => HTTPS_PROXY.get_or_init(|| read_proxy_env_var("HTTPS_PROXY")).as_deref(),
    }
  }
}

struct AgentStore<TProxyUrlProvider: ProxyProvider> {
  agents: Mutex<HashMap<(AgentKind, Option<&'static str>), ureq::Agent>>,
  logger: Arc<Logger>,
  no_proxy: NoProxy,
  proxy_url_provider: TProxyUrlProvider,
  resolver: BoundedResolver,
  unsafely_ignore_certificates: Option<UnsafelyIgnoreCertificates>,
}

impl<TProxyUrlProvider: ProxyProvider> AgentStore<TProxyUrlProvider> {
  pub fn get(&self, kind: AgentKind, url: &Url) -> Result<ureq::Agent> {
    let proxy = self.proxy_url_provider.get_proxy(kind);
    let proxy = proxy.filter(|_| match url.host_str() {
      Some(host) => !self.no_proxy.contains(host),
      None => true,
    });
    let key = (kind, proxy);
    let mut agents = self.agents.lock();
    let entry = agents.entry(key);
    Ok(match entry {
      std::collections::hash_map::Entry::Occupied(occupied_entry) => occupied_entry.get().clone(),
      std::collections::hash_map::Entry::Vacant(vacant_entry) => {
        // blocking the lock isn't too bad here because generally
        // there will only ever be one of these created ever
        let agent = self.build_agent(kind, proxy)?;
        vacant_entry.insert(agent.clone());
        agent
      }
    })
  }

  fn build_agent(&self, kind: AgentKind, proxy: Option<&str>) -> Result<ureq::Agent> {
    static CERTIFICATE_WARNING: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    let proxy = proxy.map(ureq::Proxy::new).transpose()?;
    let needs_tls = kind == AgentKind::Https || proxy.as_ref().is_some_and(|proxy| proxy.protocol() == ureq::ProxyProtocol::Https);
    let tls = if needs_tls {
      CERTIFICATE_WARNING.get_or_init(|| {
        if let Some(ignored) = &self.unsafely_ignore_certificates {
          log_warn!(
            self.logger,
            "{} Unsafely ignoring {} TLS certificates!",
            colors::yellow("Warning"),
            if ignored.0.is_empty() { "all" } else { "some" }
          );
        }
      });

      #[allow(clippy::disallowed_methods)]
      let root_store = Arc::new(get_root_cert_store(
        &self.logger,
        &|env_var| kprint_platform::environment::read_env(env_var, |key| std::env::var(key).ok()),
        &|file_path| std::fs::read(file_path),
      )?);
      let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
      let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(root_store.clone())
        .with_no_client_auth();
      if let Some(unsafe_certificates) = &self.unsafely_ignore_certificates {
        let verifier = NoCertificateVerification::new(unsafe_certificates.0.clone(), root_store, provider)?;
        config.dangerous().set_certificate_verifier(Arc::new(verifier));
      }
      Some(Arc::new(config))
    } else {
      None
    };
    let config = ureq::Agent::config_builder().max_redirects(0).http_status_as_error(false).proxy(proxy).build();
    Ok(ureq::Agent::with_parts(
      config,
      DefaultConnector::new().chain(cancel::CancelConnector).chain(TlsConnector(tls)),
      self.resolver.clone(),
    ))
  }
}

// the deadline of the request being made on this thread, which its host
// lookups give up at (see `BoundedResolver`)
thread_local! {
  static REQUEST_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Looks a host up, given as `host:port`.
type Lookup = Arc<dyn Fn(&str) -> std::io::Result<Vec<SocketAddr>> + Send + Sync>;

/// Looks hosts up for an agent's requests, giving up at the deadline of the
/// request being made on the calling thread (see
/// [`BoundedResolver::with_request_deadline`]).
///
/// A lookup itself can't be interrupted and ureq's timeout doesn't cover it,
/// so a request with a deadline does it on a thread of its own and stops
/// waiting for that thread at the deadline. That way a resolver that stalls
/// can't keep a download, and the blocking task it runs in, going past the
/// deadline. The lookup's thread goes on until the lookup gives up on its
/// own, but nothing waits for it.
#[derive(Clone)]
struct BoundedResolver {
  lookup: Lookup,
}

impl BoundedResolver {
  /// Looks hosts up with `lookup`.
  fn new(lookup: Lookup) -> Self {
    Self { lookup }
  }

  /// Looks hosts up the way the operating system does.
  fn system() -> Self {
    Self::new(Arc::new(|netloc: &str| netloc.to_socket_addrs().map(|addresses| addresses.collect())))
  }

  /// Runs `request` as the request on this thread with the deadline, which
  /// its host lookups give up at.
  fn with_request_deadline<T>(deadline: Option<Instant>, request: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
      fn drop(&mut self) {
        REQUEST_DEADLINE.set(self.0);
      }
    }
    let _restore = Restore(REQUEST_DEADLINE.replace(deadline));
    request()
  }
}

impl BoundedResolver {
  fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    let Some(deadline) = REQUEST_DEADLINE.get() else {
      return (self.lookup)(netloc);
    };
    let timed_out = || std::io::Error::new(std::io::ErrorKind::TimedOut, format!("Looking up {} timed out.", netloc));
    let remaining = deadline
      .checked_duration_since(Instant::now())
      .filter(|remaining| !remaining.is_zero())
      .ok_or_else(timed_out)?;
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new().name("dprint-host-lookup".to_string()).spawn({
      let lookup = self.lookup.clone();
      let netloc = netloc.to_string();
      // the receiver is gone once the request gave up on this
      move || drop(sender.send(lookup(&netloc)))
    })?;
    if let Some(token) = cancel::current() {
      while !token.is_cancelled() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
          break;
        }
        match receiver.recv_timeout(left.min(Duration::from_millis(50))) {
          Ok(result) => return result,
          Err(mpsc::RecvTimeoutError::Disconnected) => break,
          Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
      }
      return Err(timed_out());
    }
    receiver.recv_timeout(remaining).unwrap_or_else(|_| Err(timed_out()))
  }
}

impl std::fmt::Debug for BoundedResolver {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("BoundedResolver")
  }
}

impl Resolver for BoundedResolver {
  fn resolve(&self, uri: &ureq::http::Uri, _: &ureq::config::Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
    let netloc = uri
      .scheme()
      .zip(uri.authority())
      .and_then(|(scheme, authority)| DefaultResolver::host_and_port(scheme, authority))
      .ok_or_else(|| ureq::Error::BadUri(uri.to_string()))?;
    let mut result = self.empty();
    for address in self.resolve(&netloc)? {
      if result.try_push(address).is_err() {
        break;
      }
    }
    if result.is_empty() { Err(ureq::Error::HostNotFound) } else { Ok(result) }
  }
}

#[derive(Debug, Clone)]
pub struct UnsafelyIgnoreCertificates(Arc<Vec<String>>);

impl UnsafelyIgnoreCertificates {
  pub fn new(ic_allowlist: Vec<String>) -> Self {
    Self(Arc::new(ic_allowlist))
  }

  pub fn from_env() -> Option<Self> {
    let var = kprint_platform::environment::read_env("KPRINT_IGNORE_CERTS", |key| std::env::var_os(key))?;
    if var == "1" {
      Some(Self::new(Vec::new()))
    } else {
      let var = var.to_str()?;
      Some(Self::new(var.split(",").map(|v| v.to_string()).collect()))
    }
  }
}

mod unsafe_certs {
  use std::net::IpAddr;
  use std::sync::Arc;

  use rustls::DigitallySignedStruct;
  use rustls::RootCertStore;
  use rustls::client::WebPkiServerVerifier;
  use rustls::client::danger::HandshakeSignatureValid;
  use rustls::client::danger::ServerCertVerified;
  use rustls::client::danger::ServerCertVerifier;
  use rustls::crypto::CryptoProvider;
  use rustls::pki_types::ServerName;
  use rustls::server::VerifierBuilderError;

  // Below code copied and adapted from https://github.com/denoland/deno/blob/540fe7d9e46d6e734af1ce737adf90e8fc00dff8/ext/tls/lib.rs#L68
  // Copyright 2018-2025 the Deno authors. MIT license.

  #[derive(Debug)]
  pub struct NoCertificateVerification {
    ic_allowlist: Arc<Vec<String>>,
    default_verifier: Arc<WebPkiServerVerifier>,
  }

  impl NoCertificateVerification {
    pub fn new(ic_allowlist: Arc<Vec<String>>, root_cert_store: Arc<RootCertStore>, provider: Arc<CryptoProvider>) -> Result<Self, VerifierBuilderError> {
      Ok(Self {
        ic_allowlist,
        default_verifier: WebPkiServerVerifier::builder_with_provider(root_cert_store, provider).build()?,
      })
    }
  }

  impl ServerCertVerifier for NoCertificateVerification {
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
      self.default_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
      &self,
      end_entity: &rustls::pki_types::CertificateDer<'_>,
      intermediates: &[rustls::pki_types::CertificateDer<'_>],
      server_name: &rustls::pki_types::ServerName<'_>,
      ocsp_response: &[u8],
      now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(ServerCertVerified::assertion());
      }
      let dns_name_or_ip_address = match server_name {
        ServerName::DnsName(dns_name) => dns_name.as_ref().to_owned(),
        ServerName::IpAddress(ip_address) => Into::<IpAddr>::into(*ip_address).to_string(),
        _ => {
          // NOTE(bartlomieju): `ServerName` is a non-exhaustive enum
          // so we have this catch all errors here.
          return Err(rustls::Error::General("Unknown `ServerName` variant".to_string()));
        }
      };
      if self.ic_allowlist.contains(&dns_name_or_ip_address) {
        Ok(ServerCertVerified::assertion())
      } else {
        self
          .default_verifier
          .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
      }
    }

    fn verify_tls12_signature(
      &self,
      message: &[u8],
      cert: &rustls::pki_types::CertificateDer,
      dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(HandshakeSignatureValid::assertion());
      }
      filter_invalid_encoding_err(self.default_verifier.verify_tls12_signature(message, cert, dss))
    }

    fn verify_tls13_signature(
      &self,
      message: &[u8],
      cert: &rustls::pki_types::CertificateDer,
      dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
      if self.ic_allowlist.is_empty() {
        return Ok(HandshakeSignatureValid::assertion());
      }
      filter_invalid_encoding_err(self.default_verifier.verify_tls13_signature(message, cert, dss))
    }
  }

  fn filter_invalid_encoding_err(to_be_filtered: Result<HandshakeSignatureValid, rustls::Error>) -> Result<HandshakeSignatureValid, rustls::Error> {
    match to_be_filtered {
      Err(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)) => Ok(HandshakeSignatureValid::assertion()),
      res => res,
    }
  }
}

type Sleep = Arc<dyn Fn(Duration) + Send + Sync>;

// A detached blocking worker publishes one result, even if the initiating
// caller runs out of time. A closed channel without a value caches failure.
type GithubRefs = tokio::sync::watch::Receiver<Option<Arc<git_remote_refs::RefList>>>;

#[derive(Default)]
struct GithubSession {
  refs: Mutex<HashMap<String, GithubRefs>>,
  routes: RevisionRoutes,
}

tokio::task_local! {
  static SESSION: Arc<GithubSession>;
}

pub struct RealUrlDownloader {
  session: Arc<GithubSession>,
  #[cfg(test)]
  test_routes: HashMap<Url, test::TestServer>,
  #[cfg(test)]
  race_wait: Option<Sleep>,
  request_timeout: Duration,
  sleep: Sleep,
  progress_bars: Option<Arc<dyn ProgressReporter>>,
  agent_store: AgentStore<RealProxyUrlProvider>,
  logger: Arc<Logger>,
}

impl RealUrlDownloader {
  pub fn new(
    progress_bars: Option<Arc<dyn ProgressReporter>>,
    logger: Arc<Logger>,
    no_proxy: NoProxy,
    unsafely_ignore_certificates: Option<UnsafelyIgnoreCertificates>,
  ) -> Result<Self> {
    Ok(Self {
      #[cfg(test)]
      test_routes: Default::default(),
      #[cfg(test)]
      race_wait: None,
      session: Default::default(),
      request_timeout: Duration::from_secs(60),
      sleep: Arc::new(std::thread::sleep),
      progress_bars,
      agent_store: AgentStore {
        agents: Default::default(),
        logger: logger.clone(),
        no_proxy,
        proxy_url_provider: RealProxyUrlProvider,
        unsafely_ignore_certificates,
        resolver: BoundedResolver::system(),
      },
      logger,
    })
  }

  /// Looks hosts up with `lookup` rather than the operating system.
  #[cfg(test)]
  fn with_lookup(mut self, lookup: Lookup) -> Self {
    self.agent_store.resolver = BoundedResolver::new(lookup);
    self
  }

  /// Waits with `sleep` rather than blocking the thread.
  #[cfg(test)]
  fn with_sleep(mut self, sleep: Sleep) -> Self {
    self.sleep = sleep;
    self
  }

  pub async fn with_session<T>(future: impl std::future::Future<Output = T>) -> T {
    SESSION.scope(Default::default(), future).await
  }

  fn session(&self) -> Arc<GithubSession> {
    SESSION.try_with(Arc::clone).unwrap_or_else(|_| self.session.clone())
  }

  pub(crate) fn download_revision(&self, url: &Url) -> Option<DownloadRevision> {
    let source = GithubFile::parse(url)?;
    let session = self.session();
    source
      .path
      .rmatch_indices('/')
      .find_map(|(end, _)| session.routes.get(&source.key(&source.path[..end])))
  }

  pub(crate) fn restore_download_revision(&self, url: &Url, revision: &DownloadRevision) -> Result<()> {
    let Some(source) = GithubFile::parse(url) else {
      bail!("Invalid revision metadata for {}", url);
    };
    source.for_revision(revision.clone())?;
    self.session().routes.select(source.key(&revision.name), url, revision)
  }

  /// The original URL remains the base for relative references. Once a race
  /// succeeds, its selection is independent of any later discovery result.
  pub async fn download_with_fallback(
    self: Arc<Self>,
    url: &Url,
    deadline: Option<Instant>,
    max_len: Option<usize>,
    may_wait: bool,
  ) -> Result<Option<DownloadedFile>> {
    let deadline = self.deadline(deadline);
    if let Some(revision) = self.download_revision(url)
      && let Some(source) = GithubFile::parse(url)
    {
      let mirror = source.for_revision(revision)?;
      return self.race_downloads(url, mirror, None, deadline, max_len, may_wait).await;
    }

    let downloader = self.clone();
    let source = url.clone();
    let result = kprint_async_runtime::spawn_blocking(move || {
      let agent = downloader.get_agent(&source)?;
      downloader.inner_download(&source, 0, Some(deadline), max_len, &agent)
    })
    .await?;
    let attempt = match result {
      Ok(file) => return Ok(file),
      Err(attempt) => attempt,
    };
    if let Some(source) = attempt.github_file(url, deadline) {
      let mirror = self.github_mirror(&source, deadline).await?;
      if !mirror.revision.github_only {
        log_warn!(self.logger, "Failed downloading {}. Trying GitHub and jsDelivr.", download_label(url));
      }
      return self.race_downloads(url, mirror, Some(attempt), deadline, max_len, may_wait).await;
    }
    self.resume_retries(url.clone(), deadline, max_len, may_wait, (0, attempt)).await
  }

  async fn resume_retries(
    self: Arc<Self>,
    source: Url,
    deadline: Instant,
    max_len: Option<usize>,
    may_wait: bool,
    failed: (u8, AttemptError),
  ) -> Result<Option<DownloadedFile>> {
    if failed.1.failure.wait_before_retry(failed.0, may_wait).is_none() {
      return Err(failed.1.error);
    }
    kprint_async_runtime::spawn_blocking(move || {
      let agent = self.get_agent(&source)?;
      self
        .retry_download(&source, deadline, max_len, may_wait, &agent, failed)
        .map_err(|err| err.error)
    })
    .await?
  }

  async fn wait_for_race_retry(&self, duration: Duration) {
    #[cfg(test)]
    if let Some(record) = &self.race_wait {
      record(duration);
      return;
    }
    tokio::time::sleep(duration).await;
  }

  /// A fast error, redirect or incomplete body must not beat a complete file.
  /// Race one mirror GET against the remaining GitHub attempts. Related
  /// files start both hosts together with a fresh retry budget.
  async fn race_downloads(
    self: Arc<Self>,
    url: &Url,
    mirror: GithubMirror,
    first: Option<AttemptError>,
    deadline: Instant,
    max_len: Option<usize>,
    may_wait: bool,
  ) -> Result<Option<DownloadedFile>> {
    let raw = mirror.pinned_raw.as_ref().unwrap_or(url);
    let token = CancellationToken::new();
    let _cancel_on_return = token.clone().drop_guard();
    let github = async {
      let mut retry = u8::from(first.is_some());
      if let Some(attempt) = first
        && let Some(delay) = attempt.failure.wait_before_github_race(may_wait)
      {
        if delay >= deadline.saturating_duration_since(Instant::now()) {
          return Err(attempt);
        }
        self.wait_for_race_retry(delay).await;
      }
      loop {
        let attempt = match self.clone().candidate(raw.clone(), retry, deadline, max_len, token.clone()).await {
          Ok(file) => return Ok(file),
          Err(attempt) => attempt,
        };
        let Some(wait) = attempt
          .failure
          .wait_before_retry(retry, may_wait)
          .filter(|wait| *wait < deadline.saturating_duration_since(Instant::now()))
        else {
          return Err(attempt);
        };
        if !wait.is_zero() {
          log_warn!(self.logger, "Failed downloading {}. Trying again in {}s.", download_label(raw), wait.as_secs());
          self.wait_for_race_retry(wait).await;
        }
        retry += 1;
      }
    };
    let cdn = async {
      if mirror.revision.github_only {
        return Ok(None);
      }
      let file = self.clone().candidate(mirror.url.clone(), 0, deadline, max_len, token.clone()).await?;
      if let Some(file) = &file {
        mirror.validate_revision(file)?;
      }
      Ok::<_, AttemptError>(file)
    };
    tokio::pin!(github, cdn);
    // GitHub owns redirects and definitive misses. A CDN miss alone
    // cannot establish that the source file is absent.
    let result = tokio::select! {
      biased;
      result = &mut github => match result {
        Ok(file) => file,
        other => Self::race_result(other, cdn.await)?,
      },
      result = &mut cdn => match result {
        Ok(Some(file)) => Some(file),
        other => Self::race_result(github.await, other)?,
      },
    };
    let Some(mut file) = result else {
      return Ok(None);
    };
    if let Some(location) = file.headers.get_mut("location") {
      // Relative redirects are relative to the URL actually fetched.
      *location = raw.join(location)?.into();
    }
    self.restore_download_revision(url, &mirror.revision)?;
    // A redirect belongs to the revision that emitted it, even when its
    // target is an absolute URL outside the original route.
    file.revision = Some(mirror.revision.clone());
    if mirror.mutable_source {
      // A pinned response's immutable lifetime does not apply to a branch.
      file.headers.remove("cache-control");
    }
    Ok(Some(file))
  }

  fn race_result(github: Result<Option<DownloadedFile>, AttemptError>, cdn: Result<Option<DownloadedFile>, AttemptError>) -> Result<Option<DownloadedFile>> {
    match (github, cdn) {
      (Ok(Some(file)), _) | (_, Ok(Some(file))) => Ok(Some(file)),
      (Ok(None), _) => Ok(None),
      // Denying an optional host must not turn a transport error into a
      // policy refusal for the original URL and block stale cache recovery.
      (Err(raw), Err(cdn)) if !cdn.error.is::<kprint_platform::editor_policy::EditorApprovalRequired>() => {
        Err(cdn.error.context(format!("{:#}. The jsDelivr fallback also failed", raw.error)))
      }
      (Err(raw), _) => Err(raw.error),
    }
  }

  async fn candidate(
    self: Arc<Self>,
    url: Url,
    retry: u8,
    deadline: Instant,
    max_len: Option<usize>,
    token: CancellationToken,
  ) -> Result<Option<DownloadedFile>, AttemptError> {
    kprint_platform::editor_policy::authorize_download(&url).await?;
    kprint_async_runtime::spawn_blocking(move || {
      cancel::with_token(token, || {
        let agent = self.get_agent(&url)?;
        self.inner_download(&url, retry, Some(deadline), max_len, &agent)
      })
    })
    .await
    .map_err(anyhow::Error::from)?
  }

  async fn github_mirror(self: &Arc<Self>, source: &GithubFile<'_>, deadline: Instant) -> Result<GithubMirror> {
    if source.is_pinned() {
      return source.mirror(None);
    }
    let session = self.session();
    let key = source.repository.to_ascii_lowercase();
    let budget = (deadline.saturating_duration_since(Instant::now()) / 2).min(Duration::from_secs(2));
    let lookup = async {
      let existing = session.refs.lock().get(&key).cloned();
      let mut receiver = if let Some(existing) = existing {
        existing
      } else {
        let url = Url::parse(&format!("https://github.com/{}.git/info/refs?service=git-upload-pack", source.repository)).ok()?;
        kprint_platform::editor_policy::authorize_download(&url).await.ok()?;
        session.refs.lock().entry(key).or_insert_with(|| self.clone().fetch_github_refs(url)).clone()
      };
      // Each waiter has its own budget. Dropping it leaves discovery running.
      receiver.wait_for(Option::is_some).await.ok()?.clone()
    };
    let refs = tokio::time::timeout(budget, lookup).await.ok().flatten();
    source.mirror(refs.as_deref())
  }

  fn fetch_github_refs(self: Arc<Self>, url: Url) -> GithubRefs {
    let (sender, receiver) = tokio::sync::watch::channel(None);
    let deadline = Instant::now() + Duration::from_secs(2);
    drop(kprint_async_runtime::spawn_blocking(move || {
      let agent = self.get_agent(&url).ok()?;
      let file = self.inner_download(&url, 0, Some(deadline), Some(8 * 1024 * 1024), &agent).ok()??;
      let refs = git_remote_refs::parse_advertisement(&file.content).ok()?;
      sender.send(Some(Arc::new(refs))).ok()
    }));
    receiver
  }

  fn deadline(&self, deadline: Option<Instant>) -> Instant {
    let limit = Instant::now() + self.request_timeout;
    deadline.map_or(limit, |earlier| earlier.min(limit))
  }

  /// DNS, retries, the waits before them and reading the response share one
  /// deadline. A caller with less time left (for example an editor refresh)
  /// wins. Without `may_wait` the retries follow at once.
  pub fn download(&self, url: &Url, deadline: Option<Instant>, max_len: Option<usize>, may_wait: bool) -> Result<Option<DownloadedFile>> {
    self.download_from(url, self.deadline(deadline), max_len, may_wait).map_err(|err| err.error)
  }

  fn download_from(&self, url: &Url, deadline: Instant, max_len: Option<usize>, may_wait: bool) -> Result<Option<DownloadedFile>, AttemptError> {
    let agent = self.get_agent(url)?;
    self.download_with_retries(url, deadline, max_len, may_wait, &agent)
  }

  fn download_with_retries(
    &self,
    url: &Url,
    deadline: Instant,
    max_len: Option<usize>,
    may_wait: bool,
    agent: &ureq::Agent,
  ) -> Result<Option<DownloadedFile>, AttemptError> {
    self
      .inner_download(url, 0, Some(deadline), max_len, agent)
      .or_else(|attempt| self.retry_download(url, deadline, max_len, may_wait, agent, (0, attempt)))
  }

  fn retry_download(
    &self,
    url: &Url,
    deadline: Instant,
    max_len: Option<usize>,
    may_wait: bool,
    agent: &ureq::Agent,
    failed: (u8, AttemptError),
  ) -> Result<Option<DownloadedFile>, AttemptError> {
    let fits_deadline = |wait: &Duration| *wait < deadline.saturating_duration_since(Instant::now());
    let (mut retry_count, mut attempt) = failed;
    loop {
      let Some(wait) = attempt.failure.wait_before_retry(retry_count, may_wait).filter(fits_deadline) else {
        return Err(attempt);
      };
      log_debug!(self.logger, "Error downloading {} ({}/{}): {:#}", url, retry_count, MAX_RETRIES, attempt.error);
      if !wait.is_zero() {
        log_warn!(self.logger, "Failed downloading {}. Trying again in {}s.", download_label(url), wait.as_secs());
        if !fits_deadline(&wait) {
          return Err(attempt);
        }
        (self.sleep)(wait);
      }
      retry_count += 1;
      attempt = match self.inner_download(url, retry_count, Some(deadline), max_len, agent) {
        Ok(result) => return Ok(result),
        Err(attempt) => attempt,
      };
    }
  }

  #[cfg(test)]
  pub fn download_no_retries_for_testing(&self, url: &str) -> Result<Option<Vec<u8>>> {
    let url = Url::parse(url)?;
    let agent = self.get_agent(&url)?;
    Ok(
      self
        .inner_download(&url, 0, None, None, &agent)
        .map_err(|attempt| attempt.error)?
        .map(|r| r.content),
    )
  }

  fn get_agent(&self, url: &Url) -> Result<ureq::Agent> {
    let kind = match url.scheme() {
      "https" => AgentKind::Https,
      "http" => AgentKind::Http,
      _ => bail!("Not implemented url scheme: {}", url),
    };
    // this is expensive, but we're already in a blocking task here
    self.agent_store.get(kind, url)
  }

  fn inner_download(
    &self,
    url: &Url,
    retry_count: u8,
    deadline: Option<Instant>,
    max_len: Option<usize>,
    agent: &ureq::Agent,
  ) -> Result<Option<DownloadedFile>, AttemptError> {
    let target = url.as_str();
    #[cfg(test)]
    let target = if self.test_routes.is_empty() { target } else { &self.test_routes[url] };
    let mut request = agent.get(target);
    if let Some(deadline) = deadline {
      // the whole request, reading the response included, gives up at the
      // deadline, and so does looking up the host (see `BoundedResolver`)
      match deadline.checked_duration_since(Instant::now()) {
        Some(remaining) if !remaining.is_zero() => request = request.config().timeout_global(Some(remaining)).build(),
        _ => return Err(AttemptError::timed_out(anyhow::anyhow!("Error downloading {} - Timed out.", url))),
      }
    }
    let resp = match BoundedResolver::with_request_deadline(deadline, || request.call().map_err(Box::new)) {
      Ok(resp) => resp,
      Err(err) => {
        let failure = AttemptFailure::of_request(&err);
        let error = anyhow::anyhow!("Error downloading {} - Error: {:#}", url, err);
        return Err(AttemptError { error, failure });
      }
    };

    let status = resp.status().as_u16();
    if status == 404 {
      return Ok(None);
    }
    if status >= 400 {
      let failure = if status == 429 || status >= 500 {
        let retry_after = resp.headers().get("retry-after").and_then(|value| value.to_str().ok()?.parse().ok());
        AttemptFailure::Temporary {
          retry_after: retry_after.map(Duration::from_secs),
        }
      } else {
        AttemptFailure::Permanent
      };
      let error = anyhow::anyhow!("Error downloading {} - Error: {}", url, ureq::Error::StatusCode(status));
      return Err(AttemptError { error, failure });
    }
    if cancel::current().is_some() && url.host_str() == Some("cdn.jsdelivr.net") && (300..400).contains(&status) {
      return Err(anyhow::anyhow!("Unexpected redirect from {}", url).into());
    }
    let headers: HashMap<String, String> = resp
      .headers()
      .keys()
      .filter_map(|name| {
        resp
          .headers()
          .get(name)
          .and_then(|value| value.to_str().ok())
          .map(|value| (name.to_string(), value.to_string()))
      })
      .collect();

    if (300..400).contains(&status) {
      return Ok(Some(DownloadedFile {
        revision: None,
        headers,
        content: vec![],
      }));
    }

    let content_length = headers.get("content-length").and_then(|s| s.parse::<usize>().ok());
    // refused by what it says its length is, before any of it is reserved or read
    if let Some(max_len) = max_len
      && let Some(len) = content_length
      && len > max_len
    {
      return Err(response_too_large_error(url, Some(len), max_len).into());
    }
    let mut reader = resp.into_body().into_reader();
    let content = match read_response(
      url,
      retry_count,
      &mut reader,
      content_length.unwrap_or(0),
      max_len,
      self.progress_bars.as_deref(),
    ) {
      Ok(content) => content,
      Err(err) => {
        let failure = err.downcast_ref::<std::io::Error>().map_or(AttemptFailure::Permanent, AttemptFailure::of_io);
        let error = anyhow::anyhow!("Error downloading {} - {:#}", url, err);
        return Err(AttemptError { error, failure });
      }
    };
    // or by how much of it there turns out to be, of which only a byte over
    // the limit was read
    if let Some(max_len) = max_len
      && content.len() > max_len
    {
      return Err(response_too_large_error(url, None, max_len).into());
    }
    Ok(Some(DownloadedFile {
      revision: None,
      headers,
      content,
    }))
  }
}

/// A failed attempt to download, and whether another one may succeed.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
struct AttemptError {
  error: anyhow::Error,
  failure: AttemptFailure,
}

struct GithubMirror {
  namespace: &'static str,
  revision: DownloadRevision,
  mutable_source: bool,
  pinned_raw: Option<Url>,
  url: Url,
}

impl GithubMirror {
  fn validate_revision(&self, file: &DownloadedFile) -> Result<()> {
    if self.revision.commit.is_none() {
      if file.headers.get("warning").is_some_and(|value| value.starts_with("110 ")) {
        bail!("Stale jsDelivr revision for {}", self.url);
      }
      let name = percent_encoding::percent_decode_str(&self.revision.name).decode_utf8()?;
      let kind = file.headers.get("x-jsd-version-type").map(String::as_str);
      let matches = match self.namespace {
        "refs/heads/" => kind == Some("branch"),
        "refs/tags/" => kind == Some("version"),
        _ => matches!(kind, Some("branch" | "version")),
      };
      if !matches || file.headers.get("x-jsd-version").map(String::as_str) != Some(name.as_ref()) {
        bail!("jsDelivr did not confirm the requested revision for {}", self.url);
      }
    }
    Ok(())
  }
}

struct GithubFile<'a> {
  repository: &'a str,
  namespace: &'static str,
  path: &'a str,
  revision: &'a str,
}

impl<'a> GithubFile<'a> {
  fn is_pinned(&self) -> bool {
    self.namespace.is_empty() && git_remote_refs::ObjectId::from_hex(self.revision.as_bytes()).is_some()
  }

  fn mirror(&self, refs: Option<&git_remote_refs::RefList>) -> Result<GithubMirror> {
    let resolved = refs.filter(|_| !self.is_pinned()).and_then(|refs| self.resolve_ref(refs));
    let revision = match resolved {
      Some((name, commit)) => DownloadRevision {
        name: name.to_owned(),
        commit: Some(commit),
        github_only: false,
      },
      None => DownloadRevision {
        name: self.revision.to_owned(),
        commit: self.is_pinned().then(|| self.revision.to_owned()),
        github_only: false,
      },
    };
    let mut mirror = self.for_revision(revision)?;
    // Git forbids a branch and its prefix in the same namespace. With
    // refs/heads or refs/tags, require the CDN to confirm the name and kind.
    // Unqualified names can overlap across namespaces. Never guess when
    // discovery returned an advertisement but did not identify one ref.
    let ambiguous = self.namespace.is_empty() && self.path[self.revision.len() + 1..].contains('/');
    if mirror.revision.commit.is_none() && (refs.is_some() || ambiguous) {
      mirror.revision.github_only = true;
    }
    Ok(mirror)
  }

  fn key(&self, name: &str) -> String {
    // Delimit the namespace so prefix checks only compare refs within it.
    format!("{}/{}:{name}", self.repository.to_ascii_lowercase(), self.namespace)
  }

  fn for_revision(&self, revision: DownloadRevision) -> Result<GithubMirror> {
    let Some(file) = self.path.strip_prefix(&revision.name).and_then(|path| path.strip_prefix('/')) else {
      bail!("Invalid ref boundary for {}", self.repository);
    };
    if revision
      .commit
      .as_ref()
      .is_some_and(|sha| git_remote_refs::ObjectId::from_hex(sha.as_bytes()).is_none())
      || (revision.commit.is_none() && revision.name != self.revision)
      || (self.is_pinned() && revision.commit.as_deref() != Some(self.revision))
    {
      bail!("Invalid revision for {}", self.repository);
    }
    let version = revision.commit.as_deref().unwrap_or(&revision.name);
    Ok(GithubMirror {
      mutable_source: !self.is_pinned(),
      namespace: self.namespace,
      pinned_raw: revision
        .commit
        .as_ref()
        .map(|sha| Url::parse(&format!("https://raw.githubusercontent.com/{}/{sha}/{file}", self.repository)))
        .transpose()?,
      url: Url::parse(&format!("https://cdn.jsdelivr.net/gh/{}@{version}/{file}", self.repository))?,
      revision,
    })
  }

  fn resolve_ref(&self, refs: &git_remote_refs::RefList) -> Option<(&'a str, String)> {
    // Branches and tags may contain slashes. Match the advertised name
    // before deciding where the file path starts.
    let mut resolved = None;
    for (end, _) in self.path.match_indices('/') {
      let name = &self.path[..end];
      let decoded = percent_encoding::percent_decode_str(name).decode_utf8().ok()?;
      let target = if self.namespace.is_empty() {
        let Ok(git_remote_refs::Resolution::Ref { target, .. }) = git_remote_refs::resolve(refs, &decoded) else {
          continue;
        };
        target
      } else {
        let Some(target) = refs.get(&format!("{}{decoded}", self.namespace)) else {
          continue;
        };
        target.clone()
      };
      let commit = target.peeled.unwrap_or(target.oid);
      if resolved.is_some() {
        // e.g. refs/tags/feature and refs/heads/feature/foo.
        return None;
      }
      resolved = Some((name, commit.to_string()));
      if !self.namespace.is_empty() {
        break;
      }
    }
    resolved
  }

  fn parse(url: &'a Url) -> Option<Self> {
    // Never pass credentials or signed query parameters to another host.
    if &url[..url::Position::BeforePath] != "https://raw.githubusercontent.com" || url.query().is_some() {
      return None;
    }
    let raw = url.path().strip_prefix('/')?;
    let (owner, rest) = raw.split_once('/')?;
    let (repo, path) = rest.split_once('/')?;
    let repository = &raw[..owner.len() + 1 + repo.len()];
    let namespace = ["refs/heads/", "refs/tags/"].into_iter().find(|prefix| path.starts_with(prefix)).unwrap_or("");
    let path = &path[namespace.len()..];
    let (revision, file) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || revision.is_empty() || file.is_empty() {
      return None;
    }
    Some(GithubFile {
      repository,
      namespace,
      path,
      revision,
    })
  }
}

impl AttemptError {
  fn github_file<'a>(&self, url: &'a Url, deadline: Instant) -> Option<GithubFile<'a>> {
    if !matches!(self.failure, AttemptFailure::Temporary { .. }) || Instant::now() >= deadline {
      return None;
    }
    GithubFile::parse(url)
  }

  fn timed_out(error: anyhow::Error) -> Self {
    Self {
      error,
      failure: AttemptFailure::TimedOut,
    }
  }
}

impl From<anyhow::Error> for AttemptError {
  fn from(error: anyhow::Error) -> Self {
    Self {
      error,
      failure: AttemptFailure::Permanent,
    }
  }
}

#[derive(Debug, Clone, Copy)]
enum AttemptFailure {
  /// The attempt's time limit is what was left to the deadline, so the
  /// deadline is reached, whatever the timers say of the last few
  /// milliseconds.
  TimedOut,
  /// The server is unavailable or can't be connected to.
  Temporary { retry_after: Option<Duration> },
  /// The proxy refused to connect. ureq gives its status only as text.
  ProxyRefused,
  /// Another attempt would fail the same way.
  Permanent,
}

impl AttemptFailure {
  fn of_request(err: &ureq::Error) -> Self {
    match err {
      ureq::Error::Timeout(_) => Self::TimedOut,
      ureq::Error::Io(err) => Self::of_io(err),
      ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => Self::Temporary { retry_after: None },
      ureq::Error::ConnectProxyFailed(_) => Self::ProxyRefused,
      _ => Self::Permanent,
    }
  }

  fn of_io(err: &std::io::Error) -> Self {
    if let Some(err) = err.get_ref().and_then(|err| err.downcast_ref::<ureq::Error>()) {
      return Self::of_request(err);
    }
    if err.get_ref().is_some_and(|err| err.is::<rustls::Error>()) {
      return Self::Permanent;
    }
    match err.kind() {
      std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Self::TimedOut,
      _ => Self::Temporary { retry_after: None },
    }
  }

  /// Start the first retry alongside the mirror unless GitHub asks us to wait.
  fn wait_before_github_race(self, may_wait: bool) -> Option<Duration> {
    match self {
      Self::Temporary { retry_after } if may_wait => retry_after.filter(|delay| !delay.is_zero()),
      _ => None,
    }
  }

  /// How long to wait before the next attempt, when there should be one.
  fn wait_before_retry(self, retry_count: u8, may_wait: bool) -> Option<Duration> {
    let wait = *WAITS_BEFORE_RETRY.get(usize::from(retry_count))?;
    match self {
      Self::Temporary { retry_after } if may_wait => Some(retry_after.map_or(wait, |retry_after| retry_after.max(wait))),
      Self::Temporary { .. } | Self::ProxyRefused => Some(Duration::ZERO),
      Self::TimedOut | Self::Permanent => None,
    }
  }
}

/// Reads the response, and at most a byte more than `max_len` when that's
/// given, so the caller can tell it's over the limit.
fn read_response(
  url: &Url,
  retry_count: u8,
  reader: &mut impl Read,
  total_size: usize,
  max_len: Option<usize>,
  progress_bars: Option<&dyn ProgressReporter>,
) -> Result<Vec<u8>> {
  let mut final_bytes = Vec::new();
  final_bytes.try_reserve_exact(total_size)?;
  let mut reader = reader.take(max_len.map_or(u64::MAX, |max_len| (max_len as u64).saturating_add(1)));
  if let Some(progress_bars) = &progress_bars {
    let mut buf: [u8; 512] = [0; 512]; // ensure progress bars update often
    let mut message = format!("Downloading {}", url);
    if retry_count > 0 {
      message.push_str(&format!(" (Retry {}/{})", retry_count, MAX_RETRIES))
    }
    let pb = progress_bars.add_progress(message, ProgressBarStyle::Download, total_size);
    loop {
      let bytes_read = reader.read(&mut buf)?;
      if bytes_read == 0 {
        break;
      }
      final_bytes.extend(&buf[..bytes_read]);
      pb.set_position(final_bytes.len());
    }
    pb.finish();
  } else {
    reader.read_to_end(&mut final_bytes)?;
  }
  Ok(final_bytes)
}

#[cfg(test)]
mod test {
  use kprint_owned_child::OwnedChild;
  use std::io::BufRead;
  use std::io::ErrorKind;
  use std::io::Read;
  use std::io::Write;
  use std::net::TcpListener;
  use std::net::TcpStream;
  use std::process::Command;
  use std::process::Stdio;
  use std::sync::Arc;
  use std::sync::atomic::AtomicUsize;
  use std::sync::atomic::Ordering;
  use std::time::Duration;
  use std::time::Instant;

  use parking_lot::Mutex;

  use crate::terminal::url::ProxyProvider;
  use crate::utils::LogLevel;
  use crate::utils::Logger;
  use crate::utils::LoggerOptions;
  use crate::utils::NoProxy;

  use super::AgentStore;
  use super::BoundedResolver;
  use super::RealUrlDownloader;
  use super::read_response;

  #[test]
  fn test_agent_store() {
    struct TestProxyProvider;
    impl ProxyProvider for TestProxyProvider {
      fn get_proxy(&self, _kind: super::AgentKind) -> Option<&'static str> {
        Some("user:p@ssw0rd@localhost:9999")
      }
    }

    let logger = Arc::new(Logger::new(&LoggerOptions {
      initial_context_name: "test".to_string(),
      is_stdout_machine_readable: false,
      log_level: LogLevel::Debug,
    }));
    let agent_store = AgentStore {
      agents: Default::default(),
      logger,
      no_proxy: NoProxy::from_string("dprint.dev"),
      proxy_url_provider: TestProxyProvider,
      unsafely_ignore_certificates: None,
      resolver: BoundedResolver::system(),
    };

    let agent = agent_store.get(super::AgentKind::Http, &"http://example.com".parse().unwrap()).unwrap();
    let agent2 = agent_store.get(super::AgentKind::Http, &"http://other.com".parse().unwrap()).unwrap();
    for agent in [agent, agent2] {
      assert_eq!(agent.config().proxy().and_then(ureq::Proxy::password), Some("p@ssw0rd"));
    }

    let agent3 = agent_store.get(super::AgentKind::Http, &"http://dprint.dev".parse().unwrap()).unwrap();
    assert!(agent3.config().proxy().is_none());
  }

  #[test]
  fn unsafe_ignore_cert() {
    fn create_downloader(ignore_option: Option<Vec<String>>) -> RealUrlDownloader {
      RealUrlDownloader::new(
        None,
        Arc::new(Logger::new(&LoggerOptions {
          initial_context_name: "kprint".to_string(),
          is_stdout_machine_readable: true,
          log_level: LogLevel::Silent,
        })),
        NoProxy::from_string(""),
        ignore_option.map(|value| super::UnsafelyIgnoreCertificates(Arc::new(value))),
      )
      .unwrap()
    }

    let Some(_server) = start_deno_server() else {
      return; // ignore if the person running the test suite doesn't have Deno installed
    };

    // wait for the server to start
    {
      let downloader = create_downloader(Some(vec![]));
      for i in 1..=10 {
        let result = downloader.download_no_retries_for_testing("https://localhost:8063");
        if result.is_ok() {
          break;
        } else {
          std::thread::sleep(Duration::from_millis(10 * i));
        }
      }
    }

    // allow all
    {
      let downloader = create_downloader(Some(vec![]));
      let value = downloader.download_no_retries_for_testing("https://localhost:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // right host
    {
      let downloader = create_downloader(Some(vec!["localhost".to_string()]));
      let value = downloader.download_no_retries_for_testing("https://localhost:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // right ip
    {
      let downloader = create_downloader(Some(vec!["127.0.0.1".to_string()]));
      let value = downloader.download_no_retries_for_testing("https://127.0.0.1:8063").unwrap().unwrap();
      assert_eq!(value, "Hi".as_bytes().to_vec());
    }
    // not specified host
    {
      let downloader = create_downloader(Some(vec!["google.com".to_string()]));
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
    // not specified ip
    {
      let downloader = create_downloader(Some(vec!["1.1.1.1".to_string()]));
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
    // not configured, error
    {
      let downloader = create_downloader(None);
      let result = downloader.download_no_retries_for_testing("https://localhost:8063");
      assert!(result.is_err());
    }
  }

  fn create_silent_downloader() -> RealUrlDownloader {
    RealUrlDownloader::new(
      None,
      Arc::new(Logger::new(&LoggerOptions {
        initial_context_name: "kprint".to_string(),
        is_stdout_machine_readable: true,
        log_level: LogLevel::Silent,
      })),
      // Local test servers and fake DNS lookups must not use the system proxy.
      NoProxy::from_string("127.0.0.1,*"),
      None,
    )
    .unwrap()
  }

  /// A downloader that records its waits rather than sleeping.
  fn create_downloader_recording_waits() -> (RealUrlDownloader, Arc<Mutex<Vec<Duration>>>) {
    let waits = Arc::new(Mutex::new(Vec::new()));
    let downloader = create_silent_downloader().with_sleep({
      let waits = waits.clone();
      Arc::new(move |wait| waits.lock().push(wait))
    });
    (downloader, waits)
  }

  #[derive(Clone)]
  pub(super) struct TestServer(Arc<Listener>);

  struct Listener {
    url: String,
    stop: std::sync::mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
  }

  impl Drop for Listener {
    fn drop(&mut self) {
      let _ = self.stop.send(());
      if let Some(thread) = self.thread.take() {
        let _ = thread.join();
      }
    }
  }

  impl std::ops::Deref for TestServer {
    type Target = str;
    fn deref(&self) -> &str {
      &self.0.url
    }
  }

  impl std::fmt::Display for TestServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      f.write_str(self)
    }
  }

  /// The last URL owner stops and joins the accept loop, including on panic.
  fn start_local_server(respond: impl Fn(TcpStream) + Clone + Send + 'static) -> (TestServer, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/schema.json", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let (stop, shutdown) = std::sync::mpsc::channel();
    let thread = std::thread::spawn({
      let connections = connections.clone();
      move || loop {
        match listener.accept() {
          Ok((stream, _)) => {
            stream.set_nonblocking(false).unwrap();
            connections.fetch_add(1, Ordering::SeqCst);
            let respond = respond.clone();
            std::thread::spawn(move || respond(stream));
          }
          Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
            if shutdown.recv_timeout(Duration::from_millis(2)).is_ok() {
              break;
            }
          }
          Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
          Err(err) => panic!("test server accept failed: {err}"),
        }
      }
    });
    (
      TestServer(Arc::new(Listener {
        url,
        stop,
        thread: Some(thread),
      })),
      connections,
    )
  }

  #[test]
  fn dropping_last_server_handle_releases_the_listener() {
    let (server, _) = start_local_server(|_| {});
    let addr = super::Url::parse(&server).unwrap().socket_addrs(|| None).unwrap()[0];
    let last = server.clone();
    drop(server);
    assert!(TcpListener::bind(addr).is_err());
    drop(last);
    TcpListener::bind(addr).unwrap();
  }

  /// Downloads the url with the deadline, failing the test when it doesn't
  /// give up soon after it rather than hanging.
  fn download_before(url: &str, deadline: Duration) -> (anyhow::Result<Option<Vec<u8>>>, Duration) {
    download_before_with(create_silent_downloader(), url, deadline)
  }

  fn download_before_with(downloader: RealUrlDownloader, url: &str, deadline: Duration) -> (anyhow::Result<Option<Vec<u8>>>, Duration) {
    let (sender, receiver) = std::sync::mpsc::channel();
    let url = url::Url::parse(url).unwrap();
    std::thread::spawn(move || {
      let start = Instant::now();
      let result = downloader.download(&url, Some(start + deadline), None, true);
      sender.send((result.map(|file| file.map(|file| file.content)), start.elapsed())).unwrap();
    });
    receiver.recv_timeout(deadline + Duration::from_secs(10)).expect("the download didn't give up")
  }

  /// Downloads the url with the length limit, and gives the content or the
  /// error's text.
  fn download_at_most(url: &str, max_len: usize) -> Result<Option<Vec<u8>>, String> {
    let url = url::Url::parse(url).unwrap();
    create_silent_downloader()
      .download(&url, None, Some(max_len), true)
      .map(|file| file.map(|file| file.content))
      .map_err(|err| err.to_string())
  }

  #[test]
  fn leaves_redirects_to_the_caller_and_reports_missing_files() {
    for (response, expected_location) in [
      (b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n".as_slice(), Some("/next")),
      (b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".as_slice(), None),
    ] {
      let (url, requests) = start_local_server(move |mut stream| {
        let _ = stream.read(&mut [0; 1024]);
        stream.write_all(response).unwrap();
      });
      let result = create_silent_downloader()
        .download(&super::Url::parse(&url).unwrap(), None, None, true)
        .unwrap();
      match expected_location {
        Some(location) => {
          let file = result.unwrap();
          assert_eq!(file.headers.get("location").map(String::as_str), Some(location));
          assert!(file.content.is_empty());
        }
        None => assert!(result.is_none()),
      }
      assert_eq!(requests.load(Ordering::SeqCst), 1);
    }
  }

  #[test]
  fn refuses_a_response_over_the_limit_rather_than_reading_it() {
    // what it says its length is, before any of it is read (or reserved)
    let (url, _) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n{}");
    });
    assert_eq!(
      download_at_most(&url, 1000),
      Err(format!(
        "Error downloading {} - The response is 100000000 bytes, over the limit of 1000 bytes.",
        url
      ))
    );

    // what there turns out to be of it, when it doesn't say: read up to a
    // byte over the limit, and no further
    let (url, _) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
      // until the download stops reading and closes the connection (or, were
      // it to read on, long after it should have stopped)
      let chunk = [b'x'; 1024];
      for _ in 0..64 * 1024 {
        if stream.write_all(&chunk).is_err() {
          break;
        }
      }
    });
    assert_eq!(
      download_at_most(&url, 100_000),
      Err(format!("Error downloading {} - The response is over the limit of 100000 bytes.", url))
    );

    // within it, it's read in full
    let (url, _) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    });
    assert_eq!(download_at_most(&url, 2), Ok(Some(b"{}".to_vec())));
  }

  #[test]
  fn reads_no_more_than_a_byte_over_the_limit() {
    let url = url::Url::parse("http://localhost/schema.json").unwrap();
    let mut endless = std::io::repeat(b'x').take(1_000_000);
    let content = read_response(&url, 0, &mut endless, 0, Some(100_000), None).unwrap();
    assert_eq!(content.len(), 100_001);
    // and all of it without a limit
    let mut endless = std::io::repeat(b'x').take(1_000_000);
    let content = read_response(&url, 0, &mut endless, 0, None, None).unwrap();
    assert_eq!(content.len(), 1_000_000);
  }

  /// Whether a download that gave up at `deadline` took that long. Its
  /// time limit is the socket's, whose timer can fire a few milliseconds
  /// early on Windows (its timers tick every 15.6 ms), so the lower bound
  /// has that much slack; the upper bounds don't.
  fn gave_up_at(elapsed: Duration, deadline: Duration) -> bool {
    const TIMER_SLACK: Duration = Duration::from_millis(50);
    elapsed + TIMER_SLACK >= deadline
  }

  /// A lookup that never finishes in time, counting how often it's asked.
  fn stalled_lookup(lookups: &Arc<AtomicUsize>) -> super::Lookup {
    let lookups = lookups.clone();
    Arc::new(move |_: &str| {
      lookups.fetch_add(1, Ordering::SeqCst);
      std::thread::sleep(Duration::from_secs(60));
      Err(std::io::Error::other("the lookup gave up"))
    })
  }

  #[test]
  fn a_host_lookup_gives_up_at_the_requests_deadline() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let stalled = BoundedResolver::new(stalled_lookup(&lookups));
    let start = Instant::now();
    let err = BoundedResolver::with_request_deadline(Some(start + Duration::from_millis(200)), || stalled.resolve("stalled.invalid:80")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(err.to_string(), "Looking up stalled.invalid:80 timed out.");
    assert!(start.elapsed() >= Duration::from_millis(200), "{:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    // a deadline that passed doesn't start a lookup
    let err = BoundedResolver::with_request_deadline(Some(start), || stalled.resolve("stalled.invalid:80")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);

    // one that finishes in time gives its addresses
    let address: std::net::SocketAddr = "127.0.0.1:80".parse().unwrap();
    let quick = BoundedResolver::new(Arc::new(move |_: &str| Ok(vec![address])));
    let addresses = BoundedResolver::with_request_deadline(Some(Instant::now() + Duration::from_secs(10)), || quick.resolve("quick.invalid:80"));
    assert_eq!(addresses.unwrap(), vec![address]);

    // a request without a deadline looks hosts up on its own thread, as is
    let thread = std::thread::current().id();
    let own_thread = BoundedResolver::new(Arc::new(move |_: &str| {
      if std::thread::current().id() == thread {
        Ok(Vec::new())
      } else {
        Err(std::io::Error::other("on another thread"))
      }
    }));
    assert!(own_thread.resolve("quick.invalid:80").is_ok());
    assert!(BoundedResolver::with_request_deadline(None, || own_thread.resolve("quick.invalid:80")).is_ok());
    // and the deadline only applies while the request runs
    BoundedResolver::with_request_deadline(Some(Instant::now()), || {});
    assert!(own_thread.resolve("quick.invalid:80").is_ok());
  }

  #[test]
  fn gives_up_on_a_host_lookup_that_stalls_at_the_deadline() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let downloader = create_silent_downloader().with_lookup(stalled_lookup(&lookups));
    let (result, elapsed) = download_before_with(downloader, "http://stalled.invalid/schema.json", Duration::from_millis(500));
    let err = result.unwrap_err().to_string();
    assert!(err.starts_with("Error downloading http://stalled.invalid/schema.json"), "{}", err);
    assert!(err.contains("Looking up stalled.invalid:80 timed out."), "{}", err);
    assert!(gave_up_at(elapsed, Duration::from_millis(500)), "{:?}", elapsed);
    assert!(elapsed < Duration::from_secs(3), "{:?}", elapsed);
    // without retrying once the deadline passed
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn doesnt_retry_an_attempt_that_timed_out_under_a_deadline() {
    // an attempt's time is what's left to the deadline, so once it times
    // out the deadline is reached, whatever the timers say of the last few
    // milliseconds (which once had a retry connect a second time)
    let lookups = Arc::new(AtomicUsize::new(0));
    let downloader = create_silent_downloader().with_lookup({
      let lookups = lookups.clone();
      Arc::new(move |netloc: &str| {
        lookups.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("Looking up {} timed out.", netloc)))
      })
    });
    let (result, elapsed) = download_before_with(downloader, "http://timing-out.invalid/schema.json", Duration::from_secs(10));
    let err = result.unwrap_err().to_string();
    assert!(err.contains("Looking up timing-out.invalid:80 timed out."), "{}", err);
    assert!(elapsed < Duration::from_secs(3), "{:?}", elapsed);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);

    // The default request deadline also applies without a caller deadline.
    let lookups = Arc::new(AtomicUsize::new(0));
    let downloader = create_silent_downloader().with_lookup({
      let lookups = lookups.clone();
      Arc::new(move |_: &str| {
        lookups.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))
      })
    });
    let url = super::Url::parse("http://timing-out.invalid/schema.json").unwrap();
    assert!(downloader.download(&url, None, None, true).is_err());
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn transient_errors_still_retry_with_the_default_deadline() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let (downloader, waits) = create_downloader_recording_waits();
    let downloader = downloader.with_lookup({
      let lookups = lookups.clone();
      Arc::new(move |_| {
        lookups.fetch_add(1, Ordering::SeqCst);
        Err(std::io::ErrorKind::ConnectionReset.into())
      })
    });
    let url = super::Url::parse("http://reset.invalid/schema.json").unwrap();
    assert!(downloader.download(&url, None, None, true).is_err());
    assert_eq!(lookups.load(Ordering::SeqCst), usize::from(super::MAX_RETRIES) + 1);
    assert_eq!(*waits.lock(), super::WAITS_BEFORE_RETRY);
  }

  fn empty_response(status: &str, headers: &str) -> &'static [u8] {
    format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\nContent-Length: 0\r\n\r\n")
      .leak()
      .as_bytes()
  }

  fn start_server_responding(response: &'static [u8]) -> (TestServer, Arc<AtomicUsize>) {
    start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      let _ = stream.write_all(response);
    })
  }

  #[test]
  fn pinned_parent_ignores_fresh_child_from_another_commit() {
    use crate::environment::CliServices;
    use crate::environment::TestEnvironment;
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::resolve_path_source_to_file_with_cache as resolve;

    let fs = TestEnvironment::new();
    let parent = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/configs/project.json").unwrap();
    let child = parent.join("tombi.toml").unwrap();
    let (outage, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let setup = |digit: &str, body: &'static [u8]| {
      let sha = digit.repeat(40);
      let mut downloader = create_silent_downloader();
      let (git, _) = start_server_responding(
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n003f{sha} refs/heads/master\n0000")
          .leak()
          .as_bytes(),
      );
      downloader.test_routes.insert(
        super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap(),
        git,
      );
      for (url, response) in [(&parent, b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}".as_slice()), (&child, body)] {
        let pinned = super::Url::parse(&url.as_str().replace("refs/heads/master", &sha)).unwrap();
        let cdn = super::Url::parse(&format!(
          "https://cdn.jsdelivr.net/gh/org/repo@{sha}/configs/{}",
          url.path_segments().unwrap().next_back().unwrap()
        ))
        .unwrap();
        downloader.test_routes.insert(url.clone(), outage.clone());
        downloader.test_routes.insert(pinned, start_server_responding(response).0);
        downloader.test_routes.insert(cdn, outage.clone());
      }
      let logger = downloader.logger.clone();
      fs.clone().with_downloader(Arc::new(CliServices::for_downloads(Arc::new(downloader), logger)))
    };
    fs.run_in_runtime(async {
      let a = setup("1", b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nold");
      let b = setup("2", b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nnew");
      let relative = PathSource::new_remote(child.clone());
      let config = PathSource::new_remote(parent.clone());
      assert_eq!(resolve(relative.clone(), &a).await.unwrap().content, b"old");
      assert!(!resolve(relative.clone(), &a).await.unwrap().is_first_download);
      resolve(config.clone(), &b).await.unwrap();
      let file = resolve(relative.clone(), &b).await.unwrap();
      assert_eq!(file.content, b"new");
      assert_eq!(file.source, relative);
      assert_eq!(fs.remote_file_download_count(child.as_str()), 2);
      // The next resolution gets the pin from the cached parent itself.
      RealUrlDownloader::with_session(async {
        use crate::environment::UrlDownloader;
        assert!(b.download_revision(&child).is_none());
        assert!(!resolve(config, &b).await.unwrap().is_first_download);
        assert_eq!(b.download_revision(&child).unwrap().commit, Some("2".repeat(40)));
        assert!(!resolve(relative, &b).await.unwrap().is_first_download);
      })
      .await;
    });
  }

  #[test]
  fn failed_redirect_refresh_restores_the_cached_revision_without_changing_parent_pins() {
    use crate::environment::UrlDownloader;
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::resolve_path_source_to_file_with_cache as resolve;

    let fs = crate::environment::TestEnvironment::new();
    let alias = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/config.json").unwrap();
    let target = super::Url::parse("https://example.com/unavailable").unwrap();
    let (outage, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let setup = |digit: &str, response| {
      let mut downloader = create_silent_downloader().with_sleep(Arc::new(|_| {}));
      let sha = digit.repeat(40);
      let refs = git_remote_refs::parse_advertisement(format!("003f{sha} refs/heads/master\n0000").as_bytes()).unwrap();
      let (_, ready) = tokio::sync::watch::channel(Some(Arc::new(refs)));
      downloader.session.refs.lock().insert("org/repo".to_owned(), ready);
      let pinned = super::Url::parse(&alias.as_str().replace("refs/heads/master", &sha)).unwrap();
      let cdn = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{sha}/config.json")).unwrap();
      downloader.test_routes = [
        (alias.clone(), outage.clone()),
        (pinned, start_server_responding(response).0),
        (cdn, outage.clone()),
        (target.clone(), outage.clone()),
      ]
      .into();
      let logger = downloader.logger.clone();
      fs.clone()
        .with_downloader(Arc::new(crate::environment::CliServices::for_downloads(Arc::new(downloader), logger)))
    };
    fs.run_in_runtime(async {
      fs.set_fs_time(100);
      let source = PathSource::new_remote(alias.clone());
      let original = setup("1", b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nold");
      assert_eq!(resolve(source.clone(), &original).await.unwrap().content, b"old");
      fs.set_fs_time(10000);
      for pinned in [false, true] {
        let refresh = setup("2", empty_response("302 Found", "Location: https://example.com/unavailable\r\n"));
        if pinned {
          let parent = alias.join("parent.json").unwrap();
          refresh
            .restore_download_revision(
              &parent,
              &super::DownloadRevision {
                name: "master".into(),
                commit: Some("2".repeat(40)),
                github_only: false,
              },
            )
            .unwrap();
        }
        let result = resolve(source.clone(), &refresh).await;
        if pinned {
          assert!(result.is_err());
        } else {
          assert_eq!(result.unwrap().content, b"old");
          assert!(matches!(refresh.take_stderr_messages().as_slice(), [warning] if warning.contains("Using the cached version")));
        }
        assert_eq!(
          refresh.download_revision(&alias).unwrap().commit,
          Some(if pinned { "2" } else { "1" }.repeat(40))
        );
      }
      assert_eq!(fs.remote_file_download_count(target.as_str()), 2);
    });
  }

  #[test]
  fn checksum_refreshes_alias_when_cached_target_has_matching_bytes_but_wrong_revision() {
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::RemoteCacheMode;
    use kprint_platform::utils::resolve_path_source_with_cache_policy as resolve;
    let fs = crate::environment::TestEnvironment::new();
    let alias = super::Url::parse("https://example.com/alias").unwrap();
    let target = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/old.json").unwrap();
    let replacement = alias.join("replacement.json").unwrap();
    let checksum = kprint_platform::utils::get_sha256_checksum(b"{}");
    fs.run_in_runtime(async {
      for digit in ["1", "2"] {
        let sha = digit.repeat(40);
        let mut downloader = create_silent_downloader();
        let pin = super::DownloadRevision {
          name: "master".into(),
          commit: Some(sha.clone()),
          github_only: false,
        };
        downloader.restore_download_revision(&target.join("parent.json").unwrap(), &pin).unwrap();
        let (body, _) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}");
        let location = if digit == "1" {
          let pinned = super::Url::parse(&target.as_str().replace("refs/heads/master", &sha)).unwrap();
          let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{sha}/old.json")).unwrap();
          downloader.test_routes.insert(pinned, body);
          downloader
            .test_routes
            .insert(mirror, start_server_responding(empty_response("503 Service Unavailable", "")).0);
          &target
        } else {
          downloader.test_routes.insert(replacement.clone(), body);
          &replacement
        };
        let redirect = empty_response("302 Found", &format!("Location: {location}\r\n"));
        downloader.test_routes.insert(alias.clone(), start_server_responding(redirect).0);
        let downloader = Arc::new(downloader);
        let env = fs.clone().with_downloader(Arc::new(crate::environment::CliServices::for_downloads(
          downloader.clone(),
          downloader.logger.clone(),
        )));
        let file = resolve(PathSource::new_remote(alias.clone()), &env, RemoteCacheMode::Use, Some(&checksum))
          .await
          .unwrap();
        assert_eq!(file.source, PathSource::new_remote(location.clone()));
        assert_eq!(downloader.download_revision(&target), Some(pin));
      }
      assert_eq!(fs.remote_file_download_count(alias.as_str()), 2);
      assert_eq!(fs.remote_file_download_count(target.as_str()), 1);
      assert_eq!(fs.remote_file_download_count(replacement.as_str()), 1);
    });
  }

  #[test]
  fn checksum_rechecks_unpinned_alias_against_revision_selected_by_cached_target() {
    use crate::environment::DirectoriesEnvironment;
    use kprint_platform::cache::EnvironmentHttpCacheSys;
    use kprint_platform::cache::HttpCache;
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::RemoteCacheMode;
    use kprint_platform::utils::resolve_path_source_with_cache_policy as resolve;
    let fs = crate::environment::TestEnvironment::new();
    let target = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/target.json").unwrap();
    let alias = target.join("alias.json").unwrap();
    let checksum = kprint_platform::utils::get_sha256_checksum(b"{}");
    let (body, requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}");
    let sha = "1".repeat(40);
    let pinned = super::Url::parse(&target.as_str().replace("refs/heads/master", &sha)).unwrap();
    let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{sha}/target.json")).unwrap();
    let mut downloader = create_silent_downloader();
    downloader
      .restore_download_revision(
        &target,
        &super::DownloadRevision {
          name: "master".into(),
          commit: Some(sha),
          github_only: false,
        },
      )
      .unwrap();
    downloader.test_routes = [
      (pinned, body.clone()),
      (mirror, start_server_responding(empty_response("503 Service Unavailable", "")).0),
      (alias.clone(), body),
    ]
    .into();
    let downloader = Arc::new(downloader);
    let env = fs.clone().with_downloader(Arc::new(crate::environment::CliServices::for_downloads(
      downloader.clone(),
      downloader.logger.clone(),
    )));
    fs.run_in_runtime(async {
      resolve(PathSource::new_remote(target.clone()), &env, RemoteCacheMode::Use, None).await.unwrap();
      let cache = HttpCache::new(EnvironmentHttpCacheSys(fs.clone()), fs.get_cache_dir().join("remote"));
      cache.set(&alias, [("location".into(), target.to_string())].into(), &[]).unwrap();
      RealUrlDownloader::with_session(async {
        let origin = PathSource::new_remote(alias.clone());
        let file = resolve(origin.clone(), &env, RemoteCacheMode::Use, Some(&checksum)).await.unwrap();
        assert_eq!(file.source, origin);
        assert!(downloader.download_revision(&alias).is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
      })
      .await;
    });
  }

  #[test]
  fn failed_uncached_redirect_keeps_only_the_accepted_parent_pin() {
    use crate::environment::UrlDownloader;
    let parent = super::Url::parse("https://raw.githubusercontent.com/org/parent/master/config.json").unwrap();
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/file").unwrap();
    let mirror = super::GithubFile::parse(&source).unwrap().mirror(None).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (github, requests) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      let response = if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
        empty_response("503 Service Unavailable", "")
      } else {
        empty_response("302 Found", "Location: https://example.com/missing\r\n")
      };
      stream.write_all(response).unwrap();
    });
    let missing = super::Url::parse("https://example.com/missing").unwrap();
    let (failed, _) = start_server_responding(empty_response("404 Not Found", ""));
    let mut downloader = create_silent_downloader();
    downloader.test_routes = [(source.clone(), github), (mirror.url, failed.clone()), (missing, failed)].into();
    let parent_pin = super::DownloadRevision {
      name: "master".into(),
      commit: Some("2".repeat(40)),
      github_only: false,
    };
    downloader.restore_download_revision(&parent, &parent_pin).unwrap();
    let downloader = Arc::new(downloader);
    let fs = crate::environment::TestEnvironment::new().with_downloader(Arc::new(crate::environment::CliServices::for_downloads(
      downloader.clone(),
      downloader.logger.clone(),
    )));
    fs.run_in_runtime(async {
      let (last, result) = fs.download_file(&source).await.unwrap();
      assert_eq!(last.as_str(), "https://example.com/missing");
      assert!(result.is_none());
      assert_eq!(requests.load(Ordering::SeqCst), 2);
      assert_eq!(downloader.download_revision(&parent), Some(parent_pin));
      assert!(downloader.download_revision(&source).is_none());
    });
  }

  #[test]
  fn cached_redirects_follow_the_selected_parent_revision() {
    use crate::environment::CliServices;
    use crate::environment::TestEnvironment;
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::RemoteCacheMode;
    use kprint_platform::utils::resolve_path_source_with_cache_policy as resolve;

    let parent = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/config.json").unwrap();
    let alias = parent.join("alias.toml").unwrap();
    let origin = PathSource::new_remote(alias.clone());
    let checksum = kprint_platform::utils::get_sha256_checksum(b"new");
    let (redirect, requests) = start_server_responding(empty_response("302 Found", "Location: target.toml\r\n"));
    let (unavailable, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    for expected in [None, Some(checksum.as_str())] {
      let fs = TestEnvironment::new();
      fs.run_in_runtime(async {
        // A legacy redirect without origin metadata cannot prove its revision.
        fs.add_remote_file_redirect(alias.as_str(), "legacy.toml");
        fs.add_remote_file(parent.join("legacy.toml").unwrap().as_str(), b"legacy");
        resolve(origin.clone(), &fs, RemoteCacheMode::Use, None).await.unwrap();
        for (digit, content, hash) in [("1", "old", None), ("2", "new", expected)] {
          let sha = digit.repeat(40);
          let pinned = super::Url::parse(&alias.as_str().replace("refs/heads/master", &sha)).unwrap();
          let target = pinned.join("target.toml").unwrap();
          let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{sha}/alias.toml")).unwrap();
          let (body, _) = start_server_responding(format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{content}").leak().as_bytes());
          let mut downloader = create_silent_downloader();
          downloader.test_routes = [(pinned, redirect.clone()), (mirror, unavailable.clone()), (target.clone(), body)].into();
          let revision = super::DownloadRevision {
            name: "master".into(),
            commit: Some(sha),
            github_only: false,
          };
          downloader.restore_download_revision(&parent, &revision).unwrap();
          let logger = downloader.logger.clone();
          let env = fs.clone().with_downloader(Arc::new(CliServices::for_downloads(Arc::new(downloader), logger)));
          let file = resolve(origin.clone(), &env, RemoteCacheMode::Use, hash).await.unwrap();
          assert_eq!(file.content, content.as_bytes());
          assert_eq!(file.source, PathSource::new_remote(target));
          // Matching cached redirects and final content work without a GET.
          let cached = resolve(origin.clone(), &env, RemoteCacheMode::Use, hash).await.unwrap();
          assert_eq!(cached.content, file.content);
          assert!(!cached.is_first_download);
        }
      });
    }
    assert_eq!(requests.load(Ordering::SeqCst), 4);
  }

  #[test]
  fn first_github_retry_waits_only_for_a_positive_retry_after() {
    let delay = |retry_after, may_wait| super::AttemptFailure::Temporary { retry_after }.wait_before_github_race(may_wait);
    assert_eq!(delay(None, true), None);
    assert_eq!(delay(Some(Duration::ZERO), true), None);
    let positive = Some(Duration::from_secs(3));
    assert_eq!(delay(positive, true), positive);
    assert_eq!(delay(positive, false), None);
  }

  #[test]
  fn changed_checksum_reloads_the_branch_unless_a_parent_already_selected_a_commit() {
    use crate::environment::CliServices;
    use crate::environment::FileSystemEnvironment;
    use crate::environment::TestEnvironment;
    use kprint_config::options::ConfigArg;
    use kprint_config::options::SessionOptions;
    use kprint_config::resolution::resolve_config_from_args;
    use kprint_platform::utils::PathSource;
    use kprint_platform::utils::resolve_path_source_to_file_with_cache;

    let fs = TestEnvironment::new();
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/base.json").unwrap();
    let sha = "1".repeat(40);
    let pinned = super::Url::parse(&source.as_str().replace("refs/heads/master", &sha)).unwrap();
    let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{sha}/base.json")).unwrap();
    let (old, _) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}");
    let (outage, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let (branch, requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"lineWidth\":91}");
    let (git, _) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n003f1111111111111111111111111111111111111111 refs/heads/master\n0000");
    let setup = |raw: TestServer| {
      let mut downloader = create_silent_downloader();
      downloader.test_routes = [
        (source.clone(), raw),
        (
          super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap(),
          git.clone(),
        ),
        (pinned.clone(), old.clone()),
        (mirror.clone(), outage.clone()),
      ]
      .into();
      let downloader = Arc::new(downloader);
      let env = fs
        .clone()
        .with_downloader(Arc::new(CliServices::for_downloads(downloader.clone(), downloader.logger.clone())));
      (env, downloader)
    };
    fs.run_in_runtime(async {
      let (initial, first) = setup(outage.clone());
      resolve_path_source_to_file_with_cache(PathSource::new_remote(source.clone()), &initial)
        .await
        .unwrap();
      let pin = first.download_revision(&source).unwrap();
      let hash = kprint_platform::utils::get_sha256_checksum(br#"{"lineWidth":91}"#);
      fs.write_file("/dprint.json", &format!(r#"{{"extends":"{source}@{hash}"}}"#)).unwrap();
      let args = SessionOptions {
        config: Some(ConfigArg::PathOrUrl("/dprint.json".to_owned())),
        ..Default::default()
      };

      let (child_env, inherited) = setup(branch.clone());
      inherited.restore_download_revision(&source.join("parent.json").unwrap(), &pin).unwrap();
      let before = fs.remote_file_download_count(source.as_str());
      let err = resolve_config_from_args(&args, &child_env).await.unwrap_err();
      assert_eq!(fs.remote_file_download_count(source.as_str()), before + 1);
      assert!(format!("{err:#}").contains("Invalid checksum"), "{err:#}");
      assert_eq!(inherited.download_revision(&source), Some(pin));
      assert_eq!(requests.load(Ordering::SeqCst), 0);

      let (fresh, _) = setup(branch);
      resolve_config_from_args(&args, &fresh).await.unwrap();
      assert_eq!(requests.load(Ordering::SeqCst), 1);
    });
  }

  #[test]
  fn overlapping_cached_refs_are_rejected_in_either_order() {
    let root = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/").unwrap();
    let route = |name: &str, digit: &str| {
      (
        root.join(&format!("{name}/config.json")).unwrap(),
        super::DownloadRevision {
          name: name.to_owned(),
          commit: Some(digit.repeat(40)),
          github_only: false,
        },
      )
    };
    let short = route("feature", "1");
    let long = route("feature/foo", "2");
    for ((parent, selected), (other, conflicting)) in [(&long, &short), (&short, &long)] {
      let downloader = create_silent_downloader();
      downloader.restore_download_revision(parent, selected).unwrap();
      assert!(downloader.restore_download_revision(other, conflicting).is_err());
      let child = root.join("feature/foo/tombi.toml").unwrap();
      assert_eq!(downloader.download_revision(&child).as_ref(), Some(selected));
      let (sibling, revision) = route("feature2", "3");
      downloader.restore_download_revision(&sibling, &revision).unwrap();
    }
  }

  #[test]
  fn cached_refs_in_different_namespaces_do_not_overlap() {
    let unqualified = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/config.json").unwrap();
    let qualified = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/config.json").unwrap();
    let revision = |name: &str, digit: &str| super::DownloadRevision {
      name: name.to_owned(),
      commit: Some(digit.repeat(40)),
      github_only: false,
    };
    let unqualified = (unqualified, revision("refs", "1"));
    let qualified = (qualified, revision("master", "2"));
    for (first, second) in [(&unqualified, &qualified), (&qualified, &unqualified)] {
      let downloader = create_silent_downloader();
      for (url, pin) in [first, second] {
        downloader.restore_download_revision(url, pin).unwrap();
      }
      for (url, pin) in [first, second] {
        assert_eq!(downloader.download_revision(&url.join("child.json").unwrap()).as_ref(), Some(pin));
      }
    }
  }

  #[test]
  fn github_only_parent_keeps_children_on_origin_after_late_discovery() {
    let parent = super::Url::parse("https://raw.githubusercontent.com/org/repo/master/configs/project.json").unwrap();
    let child = parent.join("tombi.toml").unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (github, _) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      let response = if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
        empty_response("503 Service Unavailable", "")
      } else {
        empty_response("200 OK", "")
      };
      stream.write_all(response).unwrap();
    });
    let (publish, pending) = tokio::sync::watch::channel(None);
    let mut downloader = create_silent_downloader();
    downloader.session.refs.lock().insert("org/repo".to_owned(), pending);
    downloader.test_routes = [(parent.clone(), github.clone()), (child.clone(), github)].into();
    let downloader = Arc::new(downloader);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async {
      let deadline = Instant::now() + Duration::from_secs(5);
      let file = downloader
        .clone()
        .download_with_fallback(&parent, Some(deadline), None, false)
        .await
        .unwrap()
        .unwrap();
      let revision = file.revision.unwrap();
      assert_eq!(revision.commit, None);
      let refs = git_remote_refs::parse_advertisement(b"003f1111111111111111111111111111111111111111 refs/heads/master\n0000").unwrap();
      publish.send(Some(Arc::new(refs))).unwrap();
      assert_eq!(downloader.download_revision(&child).as_ref(), Some(&revision));
      let file = downloader.clone().download_with_fallback(&child, None, None, false).await.unwrap().unwrap();
      assert_eq!(file.revision.as_ref(), Some(&revision));
      let restored = create_silent_downloader();
      restored.restore_download_revision(&parent, &revision).unwrap();
      let mirror = super::GithubFile::parse(&child)
        .unwrap()
        .for_revision(restored.download_revision(&child).unwrap())
        .unwrap();
      assert!(mirror.revision.github_only);
      assert!(mirror.pinned_raw.is_none());
    });
  }

  #[test]
  fn late_discovery_does_not_repin_a_mutable_parent() {
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/master/config.json").unwrap();
    let mirror = super::Url::parse("https://cdn.jsdelivr.net/gh/org/repo@master/config.json").unwrap();
    let (github, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let (cdn, requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nx-jsd-version-type: branch\r\nx-jsd-version: master\r\nContent-Length: 2\r\n\r\n{}");
    let (publish, pending) = tokio::sync::watch::channel(None);
    let mut downloader = create_silent_downloader();
    downloader.session.refs.lock().insert("org/repo".to_owned(), pending);
    let child = source.join("tombi.toml").unwrap();
    downloader.test_routes = [
      (source.clone(), github.clone()),
      (child.clone(), github),
      (mirror.join("tombi.toml").unwrap(), cdn.clone()),
      (mirror, cdn),
    ]
    .into();
    let downloader = Arc::new(downloader);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    runtime.block_on(async {
      let deadline = Instant::now() + Duration::from_secs(5);
      let parent = downloader
        .clone()
        .download_with_fallback(&source, Some(deadline), None, false)
        .await
        .unwrap()
        .unwrap();
      assert_eq!(parent.revision.as_ref().unwrap().commit, None);
      let refs = git_remote_refs::parse_advertisement(b"003f1111111111111111111111111111111111111111 refs/heads/master\n0000").unwrap();
      publish.send(Some(Arc::new(refs))).unwrap();
      let file = downloader.download_with_fallback(&child, None, None, false).await.unwrap().unwrap();
      assert_eq!(file.revision, parent.revision);
      assert_eq!(requests.load(Ordering::SeqCst), 2);
    });
  }

  #[test]
  fn github_404_cancels_stalled_cdn() {
    for headers in ["", "Retry-After: 0\r\n"] {
      check_immediate_retry_with_stalled_cdn(headers);
    }
  }

  fn check_immediate_retry_with_stalled_cdn(headers: &str) {
    let unavailable = empty_response("503 Service Unavailable", headers);
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/missing.toml").unwrap();
    let mirror = super::GithubFile::parse(&source).unwrap().mirror(None).unwrap();
    let (started, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(std::sync::Mutex::new(wait));
    let (closed, observed) = std::sync::mpsc::channel();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (github, requests) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
        stream.write_all(unavailable).unwrap();
      } else {
        wait.lock().unwrap().recv_timeout(Duration::from_secs(8)).unwrap();
        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").unwrap();
      }
    });
    let (cdn, downloads) = start_local_server(move |mut stream| {
      let mut request = Vec::new();
      while !request.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        request.push(byte[0]);
      }
      stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8192\r\n\r\npartial").unwrap();
      started.send(()).unwrap();
      closed.send(stream.read(&mut [0]).unwrap()).unwrap();
    });
    let (mut downloader, waits) = create_downloader_recording_waits();
    downloader.race_wait = Some(downloader.sleep.clone());
    downloader.test_routes = [(source.clone(), github), (mirror.url, cdn)].into();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    // The CDN never finishes its response. Require the 404 to win before the request can time out.
    let result = runtime.block_on(async {
      tokio::time::timeout(Duration::from_secs(10), Arc::new(downloader).download_with_fallback(&source, None, None, true))
        .await
        .expect("404 did not stop the download while the CDN was stalled")
        .unwrap()
    });
    assert!(result.is_none());
    assert!(waits.lock().is_empty(), "the first GitHub retry must start immediately");
    assert_eq!(observed.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(downloads.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn github_redirect_survives_a_race_but_cdn_redirect_does_not() {
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/file").unwrap();
    let mirror = super::GithubFile::parse(&source).unwrap().mirror(None).unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (github, _) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
        stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").unwrap();
      } else {
        stream
          .write_all(b"HTTP/1.1 302 Found\r\nLocation: https://example.com/next\r\nContent-Length: 0\r\n\r\n")
          .unwrap();
      }
    });
    let (cdn, _) = start_server_responding(empty_response("302 Found", "Location: wrong\r\n"));
    let mut downloader = create_silent_downloader();
    downloader.test_routes = [(source.clone(), github), (mirror.url, cdn)].into();
    let target = super::Url::parse("https://example.com/next").unwrap();
    let (body, requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}");
    downloader.test_routes.insert(target.clone(), body);
    let downloader = Arc::new(downloader);
    let fs = crate::environment::TestEnvironment::new().with_downloader(Arc::new(crate::environment::CliServices::for_downloads(
      downloader.clone(),
      downloader.logger.clone(),
    )));
    fs.run_in_runtime(async {
      use kprint_platform::utils::PathSource;
      use kprint_platform::utils::resolve_path_source_to_file_with_cache as resolve;
      for cached in [false, true] {
        RealUrlDownloader::with_session(async {
          assert!(downloader.download_revision(&source).is_none());
          let file = resolve(PathSource::new_remote(source.clone()), &fs).await.unwrap();
          assert_eq!(file.source, PathSource::new_remote(target.clone()));
          assert_eq!(file.is_first_download, !cached);
          assert_eq!(downloader.download_revision(&source).unwrap().commit, Some("1".repeat(40)));
        })
        .await;
      }
    });
    assert_eq!(requests.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn unresolved_slash_refs_cannot_select_a_different_cdn_file() {
    let refs = git_remote_refs::parse_advertisement(
      b"003f1111111111111111111111111111111111111111 refs/tags/feature\n\
        00442222222222222222222222222222222222222222 refs/heads/feature/foo\n0000",
    )
    .unwrap();
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/feature/foo/config.json").unwrap();
    let parsed = super::GithubFile::parse(&source).unwrap();
    assert!(parsed.mirror(None).unwrap().revision.github_only);
    assert!(parsed.mirror(Some(&refs)).unwrap().revision.github_only);
    let branch = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/heads/feature/foo/config.json").unwrap();
    let parsed = super::GithubFile::parse(&branch).unwrap();
    assert_eq!(parsed.mirror(Some(&refs)).unwrap().revision.commit, Some("2".repeat(40)));
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/feature/file").unwrap();
    let mirror = super::GithubFile::parse(&source).unwrap().mirror(None).unwrap();
    let mut file = super::DownloadedFile {
      revision: None,
      headers: [
        ("x-jsd-version-type".to_owned(), "branch".to_owned()),
        ("x-jsd-version".to_owned(), "other".to_owned()),
      ]
      .into(),
      content: vec![],
    };
    assert!(mirror.validate_revision(&file).is_err());
    file.headers.insert("x-jsd-version".to_owned(), "feature".to_owned());
    file.headers.insert("warning".to_owned(), "110 edge \"Response is stale\"".to_owned());
    assert!(mirror.validate_revision(&file).is_err());
  }

  #[test]
  fn raw_github_outage_uses_jsdelivr_for_config_and_relative_file() {
    check_relative_download(false, true);
  }

  #[test]
  fn jsdelivr_outage_for_relative_file_uses_pinned_github_without_rediscovery() {
    check_relative_download(true, true);
  }

  #[test]
  fn relative_file_races_original_raw_ref_when_discovery_fails() {
    check_relative_download(true, false);
  }

  fn check_relative_download(cdn_outage: bool, resolved: bool) {
    use kprint_config::PluginConfigFile;
    use kprint_config::options::ConfigArg;
    use kprint_config::options::SessionOptions;
    use kprint_config::resolution::ConfigMapValue;
    use kprint_config::resolution::resolve_config_from_args;

    let environment = crate::environment::TestEnvironment::new();
    // Hold each winner until the other host has received its request.
    let pair = |body: &'static [u8], expected: usize| {
      let (ready, wait) = std::sync::mpsc::channel();
      let wait = Arc::new(std::sync::Mutex::new(wait));
      let unavailable = empty_response("503 Service Unavailable", "");
      let loser = start_local_server(move |mut stream| {
        let _ = stream.read(&mut [0; 1024]);
        let _ = stream.write_all(unavailable);
        let _ = ready.send(());
      });
      let winner = start_local_server(move |mut stream| {
        let _ = stream.read(&mut [0; 1024]);
        for _ in 0..expected {
          wait.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let _ = stream.write_all(
          b"HTTP/1.1 200 OK\r\nx-jsd-version-type: branch\r\nx-jsd-version: master\r\nCache-Control: immutable, max-age=31536000\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.write_all(body);
      });
      (loser, winner)
    };
    let (initial, attempts) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let ((github, retries), (config, configs)) = pair(br#"{"toml":{"configFile":"tombi.toml"}}"#, if resolved { 1 } else { 2 });
    let ((unavailable, failures), (tombi, files)) = pair(b"indent = 2", 1);
    let source = super::Url::parse("https://raw.githubusercontent.com/kjanat/kjanat/refs/heads/master/configs/dprint.remote.json").unwrap();
    let discovery = super::Url::parse("https://github.com/kjanat/kjanat.git/info/refs?service=git-upload-pack").unwrap();
    let (advertisement, lookups) = start_server_responding(if resolved {
      b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n001e# service=git-upload-pack\n0000003f1111111111111111111111111111111111111111 refs/heads/master\n0000"
    } else {
      empty_response("503 Service Unavailable", "")
    });
    let sha = "1111111111111111111111111111111111111111";
    let revision = if resolved { sha } else { "master" };
    let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/kjanat/kjanat@{revision}/configs/dprint.remote.json")).unwrap();
    let raw = super::Url::parse(&source.as_str().replace("refs/heads/master", if resolved { sha } else { "refs/heads/master" })).unwrap();
    let (mut downloader, waits) = create_downloader_recording_waits();
    let (cdn_child, raw_child) = if cdn_outage { (unavailable, tombi) } else { (tombi, unavailable) };
    downloader.test_routes = [
      (discovery, advertisement),
      (source.clone(), initial),
      (mirror.clone(), config),
      (mirror.join("tombi.toml").unwrap(), cdn_child),
      (raw.join("tombi.toml").unwrap(), raw_child),
    ]
    .into();
    if resolved {
      downloader.test_routes.insert(raw, github);
    } else {
      // The unpinned retry goes to the same URL as the initial request.
      downloader.test_routes.insert(source.clone(), github);
    }
    let downloader = Arc::new(downloader);
    environment.run_in_runtime(async {
      let file = downloader.clone().download_with_fallback(&source, None, None, true).await.unwrap().unwrap();
      assert!(!file.headers.contains_key("cache-control"));
      environment.add_remote_file_bytes(source.as_str(), file.content);
      let args = SessionOptions {
        config: Some(ConfigArg::PathOrUrl(source.to_string())),
        ..Default::default()
      };
      let resolved = resolve_config_from_args(&args, &environment).await.unwrap();
      let ConfigMapValue::PluginConfig(config) = &resolved.plugins.config["toml"] else {
        panic!("missing toml config")
      };
      let Some(PluginConfigFile::RemotePath { url, .. }) = &config.config_file else {
        panic!("expected remote configFile")
      };
      let relative = super::Url::parse(url).unwrap();
      assert_eq!(relative, source.join("tombi.toml").unwrap());
      let file = downloader.download_with_fallback(&relative, None, None, true).await.unwrap().unwrap();
      assert!(!file.headers.contains_key("cache-control"));
      assert_eq!(file.content, b"indent = 2");
    });
    assert_eq!(attempts.load(Ordering::SeqCst) + retries.load(Ordering::SeqCst), 2);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(configs.load(Ordering::SeqCst), 1);
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    assert_eq!(files.load(Ordering::SeqCst), 1);
    assert!(waits.lock().is_empty());
  }

  #[test]
  fn github_retry_honors_retry_after_and_cancels_stalled_mirror() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    let unavailable = empty_response("503 Service Unavailable", "Retry-After: 1\r\n");
    let (github, requests) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      let _ = stream.write_all(if ATTEMPTS.fetch_add(1, Ordering::SeqCst) < 2 {
        unavailable
      } else {
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
      });
    });
    let (closed, observed) = std::sync::mpsc::channel();
    let (cdn, _) = start_local_server(move |mut stream| {
      let mut headers = Vec::new();
      while !headers.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
      }
      stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\npartial").unwrap();
      closed.send(stream.read(&mut [0]).unwrap()).unwrap();
    });
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/file").unwrap();
    let mirror = super::Url::parse("https://cdn.jsdelivr.net/gh/org/repo@1111111111111111111111111111111111111111/file").unwrap();
    let mut downloader = create_silent_downloader();
    let start = Instant::now();
    downloader.test_routes = [(source.clone(), github), (mirror, cdn)].into();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let file = runtime
      .block_on(Arc::new(downloader).download_with_fallback(&source, Some(start + Duration::from_secs(5)), None, true))
      .unwrap()
      .unwrap();
    assert_eq!(file.content, b"{}");
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert!(start.elapsed() >= Duration::from_secs(3));
    assert_eq!(observed.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
  }

  #[test]
  fn concurrent_github_fallbacks_share_one_lookup_per_run() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let discovery = super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap();
    let (advertisement, lookups) = start_server_responding(
      b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n003f1111111111111111111111111111111111111111 refs/heads/master\n003a2222222222222222222222222222222222222222 refs/tags/v1\n0000",
    );
    let branch = super::Url::parse("https://raw.githubusercontent.com/org/repo/master/config.json").unwrap();
    let tag = super::Url::parse("https://raw.githubusercontent.com/org/repo/refs/tags/v1/tombi.toml").unwrap();
    let branch = super::GithubFile::parse(&branch).unwrap();
    let tag = super::GithubFile::parse(&tag).unwrap();
    let mut downloader = create_silent_downloader();
    downloader.test_routes.insert(discovery, advertisement);
    let downloader = Arc::new(downloader);
    for run in 1..=2 {
      runtime.block_on(RealUrlDownloader::with_session(async {
        let deadline = Instant::now() + Duration::from_secs(60);
        let (first, second) = tokio::join!(downloader.github_mirror(&branch, deadline), downloader.github_mirror(&tag, deadline));
        assert_eq!(first.unwrap().url.path(), "/gh/org/repo@1111111111111111111111111111111111111111/config.json");
        assert_eq!(second.unwrap().url.path(), "/gh/org/repo@2222222222222222222222222222222222222222/tombi.toml");
      }));
      assert_eq!(lookups.load(Ordering::SeqCst), run);
    }
  }

  #[test]
  fn jsdelivr_uses_mutable_refs_when_discovery_fails_and_skips_discovery_for_commits() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let (github, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let (unavailable, lookups) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let (cdn, requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nx-jsd-version-type: branch\r\nx-jsd-version: master\r\nContent-Length: 2\r\n\r\n{}");
    for revision in ["master", "1111111111111111111111111111111111111111"] {
      let source = super::Url::parse(&format!("https://raw.githubusercontent.com/org/repo/{revision}/file")).unwrap();
      let mirror = super::Url::parse(&format!("https://cdn.jsdelivr.net/gh/org/repo@{revision}/file")).unwrap();
      let discovery = super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap();
      let mut downloader = create_silent_downloader();
      let other = source.join("../another-branch/file").unwrap();
      let (raw, other_requests) = start_server_responding(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nraw");
      downloader.test_routes = [
        (source.clone(), github.clone()),
        (source.join("relative.toml").unwrap(), github.clone()),
        (discovery, unavailable.clone()),
        (mirror.join("relative.toml").unwrap(), cdn.clone()),
        (mirror, cdn.clone()),
        (other.clone(), raw),
      ]
      .into();
      let downloader = Arc::new(downloader);
      runtime.block_on(async {
        for url in [&source, &source.join("relative.toml").unwrap()] {
          let file = downloader.clone().download_with_fallback(url, None, None, false).await.unwrap().unwrap();
          assert_eq!(file.content, b"{}");
        }
        let file = downloader.download_with_fallback(&other, None, None, false).await.unwrap().unwrap();
        assert_eq!(file.content, b"raw");
      });
      assert_eq!(other_requests.load(Ordering::SeqCst), 1);
    }
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 4);
  }

  #[test]
  fn jsdelivr_respects_explicit_git_namespaces_and_peels_tags() {
    let refs = git_remote_refs::parse_advertisement(
      b"00431111111111111111111111111111111111111111 refs/heads/release/v1\n\
        003d1111111111111111111111111111111111111111 refs/heads/v1+2\n\
        003b1111111111111111111111111111111111111111 refs/heads/v1\n\
        003a2222222222222222222222222222222222222222 refs/tags/v1\n\
        003d3333333333333333333333333333333333333333 refs/tags/v1^{}\n0000",
    )
    .unwrap();
    let attempt = super::AttemptError {
      failure: super::AttemptFailure::Temporary { retry_after: None },
      error: anyhow::anyhow!("unavailable"),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    for (revision, expected) in [
      ("refs/tags/%761", "3333333333333333333333333333333333333333"),
      ("refs/heads/v1%2B2", "1111111111111111111111111111111111111111"),
      ("refs/heads/release/v1", "1111111111111111111111111111111111111111"),
      ("refs/heads/v1", "1111111111111111111111111111111111111111"),
      ("refs/tags/v1", "3333333333333333333333333333333333333333"),
      ("v1", "3333333333333333333333333333333333333333"),
      ("refs/heads/master", "master"),
    ] {
      let url = super::Url::parse(&format!("https://raw.githubusercontent.com/org/repo/{revision}/configs/a%20b")).unwrap();
      let source = attempt.github_file(&url, deadline).unwrap();
      assert_eq!(
        source.mirror(Some(&refs)).unwrap().url.as_str(),
        format!("https://cdn.jsdelivr.net/gh/org/repo@{expected}/configs/a%20b")
      );
    }
  }

  #[test]
  fn discovery_wait_is_bounded_per_caller_and_survives_the_first_timeout() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/master/file").unwrap();
    let file = super::GithubFile::parse(&source).unwrap();
    let discovery = super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap();
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(std::sync::Mutex::new(wait));
    let (server, lookups) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      wait.lock().unwrap().recv_timeout(Duration::from_secs(3)).unwrap();
      stream
        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n003f1111111111111111111111111111111111111111 refs/heads/master\n0000")
        .unwrap();
    });
    let mut downloader = create_silent_downloader();
    downloader.test_routes.insert(discovery, server);
    let downloader = Arc::new(downloader);
    runtime.block_on(async {
      let now = Instant::now();
      let short = async {
        let deadline = now + Duration::from_millis(400);
        let fallback = downloader.github_mirror(&file, deadline).await.unwrap();
        assert!(Instant::now() < deadline);
        assert!(fallback.pinned_raw.is_none());
        release.send(()).unwrap();
      };
      let long = downloader.github_mirror(&file, now + Duration::from_secs(5));
      let (_, pinned) = tokio::join!(biased; short, long);
      assert!(pinned.unwrap().pinned_raw.is_some());
    });
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn denied_mirror_leaves_transport_error_for_cached_config_recovery() {
    use kprint_platform::editor_policy::*;
    struct GithubOnly;
    #[kprint_async_runtime::async_trait(?Send)]
    impl EditorAuthorizer for GithubOnly {
      async fn authorize(&self, operation: EditorOperation<'_>) -> anyhow::Result<()> {
        if let EditorOperation::Download(url) = operation
          && url.host_str() == Some("cdn.jsdelivr.net")
        {
          return Err(EditorApprovalRequired("mirror denied".to_string()).into());
        }
        Ok(())
      }
    }
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/file").unwrap();
    let (github, requests) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let mut downloader = create_silent_downloader();
    downloader.test_routes.insert(source.clone(), github);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let result = runtime.block_on(EditorPolicy::new(Arc::new(GithubOnly)).scope(Arc::new(downloader).download_with_fallback(&source, None, None, false)));
    let Err(err) = result else { panic!("expected GitHub failure") };
    assert!(!err.is::<EditorApprovalRequired>());
    assert!(err.to_string().contains("503"));
    assert_eq!(requests.load(Ordering::SeqCst), 4);
  }

  #[test]
  fn empty_files_win_races_and_only_github_can_confirm_a_missing_file() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/1111111111111111111111111111111111111111/file.toml").unwrap();
    let mirror = super::GithubFile::parse(&source).unwrap().mirror(None).unwrap();
    let (github, _) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let (cdn, _) = start_server_responding(empty_response("200 OK", "Cache-Control: immutable\r\n"));
    let (missing, _) = start_server_responding(empty_response("404 Not Found", ""));
    let child = source.join("child.toml").unwrap();
    let mut downloader = create_silent_downloader();
    downloader.test_routes = [
      (source.clone(), github.clone()),
      (mirror.url.clone(), cdn),
      (child.clone(), github),
      (mirror.url.join("child.toml").unwrap(), missing),
    ]
    .into();
    let downloader = Arc::new(downloader);
    runtime.block_on(async {
      let file = downloader.clone().download_with_fallback(&source, None, None, false).await.unwrap().unwrap();
      assert!(file.content.is_empty());
      assert_eq!(file.headers["cache-control"], "immutable");
      assert!(downloader.download_with_fallback(&child, None, None, false).await.is_err());
    });
  }

  #[test]
  fn unresolved_branch_and_tag_require_matching_cdn_namespaces() {
    for (namespace, kind) in [("heads", "branch"), ("tags", "version")] {
      let url = super::Url::parse(&format!("https://raw.githubusercontent.com/org/repo/refs/{namespace}/release/file")).unwrap();
      let mirror = super::GithubFile::parse(&url).unwrap().mirror(None).unwrap();
      for actual in ["branch", "version", ""] {
        let file = super::DownloadedFile {
          revision: None,
          headers: [
            ("x-jsd-version-type".to_string(), actual.to_string()),
            ("x-jsd-version".to_string(), "release".to_string()),
          ]
          .into(),
          content: Vec::new(),
        };
        assert_eq!(mirror.validate_revision(&file).is_ok(), actual == kind);
      }
    }
  }

  #[test]
  fn jsdelivr_failure_preserves_the_original_error_and_size_limit() {
    let source = super::Url::parse("https://raw.githubusercontent.com/org/repo/master/file").unwrap();
    let mirror = super::Url::parse("https://cdn.jsdelivr.net/gh/org/repo@master/file").unwrap();
    let (github, _) = start_server_responding(empty_response("503 Service Unavailable", "Retry-After: 120\r\n"));
    for response in [
      empty_response("404 Not Found", ""),
      empty_response("503 Service Unavailable", ""),
      b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata",
    ] {
      let (cdn, requests) = start_server_responding(response);
      let mut downloader = create_silent_downloader();
      let discovery = super::Url::parse("https://github.com/org/repo.git/info/refs?service=git-upload-pack").unwrap();
      downloader.test_routes = [(source.clone(), github.clone()), (discovery, github.clone()), (mirror.clone(), cdn)].into();
      let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
      let downloader = Arc::new(downloader);
      let Err(err) = runtime.block_on(downloader.clone().download_with_fallback(&source, None, Some(3), true)) else {
        panic!("expected the mirror to fail")
      };
      assert!(err.to_string().contains("http status: 503"), "{err}");
      assert!(downloader.download_revision(&source).is_none());
      assert_eq!(requests.load(Ordering::SeqCst), 1);
      if response.starts_with(b"HTTP/1.1 200") {
        assert!(format!("{err:#}").contains("over the limit of 3 bytes"));
      }
    }
  }

  #[test]
  fn jsdelivr_only_mirrors_public_raw_files_after_temporary_failures() {
    let mut attempt = super::AttemptError {
      failure: super::AttemptFailure::Temporary { retry_after: None },
      error: anyhow::anyhow!("unavailable"),
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let raw = super::Url::parse("https://raw.githubusercontent.com/org/repo/master/file.json").unwrap();
    for (path, expected) in [
      ("master/file.json", "master/file.json"),
      ("refs/tags/v1/a%20b#part", "v1/a%20b"),
      ("abc123/file", "abc123/file"),
    ] {
      let url = raw.join(&format!("/org/repo/{path}")).unwrap();
      assert_eq!(
        attempt.github_file(&url, deadline).unwrap().mirror(None).unwrap().url.as_str(),
        format!("https://cdn.jsdelivr.net/gh/org/repo@{expected}")
      );
    }
    for url in [
      "https://raw.githubusercontent.com.example.org/org/repo/master/file",
      "https://user@raw.githubusercontent.com/org/repo/master/file",
      "https://raw.githubusercontent.com/org/repo/master/file?token=secret",
      "https://raw.githubusercontent.com/org/repo/refs/heads/master",
      "https://raw.githubusercontent.com/org/repo/master",
    ] {
      assert!(attempt.github_file(&super::Url::parse(url).unwrap(), deadline).is_none());
    }
    assert!(attempt.github_file(&raw, Instant::now()).is_none());
    attempt.failure = super::AttemptFailure::Permanent;
    assert!(attempt.github_file(&raw, deadline).is_none());
  }

  #[test]
  fn waits_before_retrying_only_what_can_pass() {
    for (status, headers, expected_waits) in [
      ("503 Service Unavailable", "", [1, 2, 4].as_slice()),
      ("429 Too Many Requests", "", &[1, 2, 4]),
      ("429 Too Many Requests", "Retry-After: 5\r\n", &[5, 5, 5]),
      ("503 Service Unavailable", "Retry-After: 2\r\n", &[2, 2, 4]),
      ("503 Service Unavailable", "Retry-After: Fri, 25 Dec 2026 12:00:00 GMT\r\n", &[1, 2, 4]),
      // past the default deadline
      ("503 Service Unavailable", "Retry-After: 120\r\n", &[]),
      ("503 Service Unavailable", "Retry-After: 18446744073709551615\r\n", &[]),
      ("400 Bad Request", "", &[]),
      ("403 Forbidden", "Retry-After: 1\r\n", &[]),
    ] {
      let (url, requests) = start_server_responding(empty_response(status, headers));
      let (downloader, waits) = create_downloader_recording_waits();
      let Err(err) = downloader.download(&super::Url::parse(&url).unwrap(), None, None, true) else {
        panic!("expected {status} to fail")
      };
      assert_eq!(err.to_string(), format!("Error downloading {} - Error: http status: {}", url, &status[..3]));
      let waits = waits.lock().iter().map(Duration::as_secs).collect::<Vec<_>>();
      assert_eq!(waits, expected_waits, "{status} {headers}");
      assert_eq!(requests.load(Ordering::SeqCst), expected_waits.len() + 1, "{status} {headers}");
    }
  }

  #[test]
  fn downloads_once_the_server_is_available_again() {
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    let unavailable = empty_response("503 Service Unavailable", "");
    let (url, _) = start_local_server(move |mut stream| {
      let _ = stream.read(&mut [0; 1024]);
      let _ = stream.write_all(if REQUESTS.fetch_add(1, Ordering::SeqCst) < 2 {
        unavailable
      } else {
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"
      });
    });
    let (downloader, waits) = create_downloader_recording_waits();
    let file = downloader.download(&super::Url::parse(&url).unwrap(), None, None, true).unwrap().unwrap();
    assert_eq!(file.content, b"{}");
    assert_eq!(*waits.lock(), super::WAITS_BEFORE_RETRY[..2]);
  }

  #[test]
  fn never_waits_past_the_deadline() {
    for (time_left, expected_waits) in [(Duration::from_millis(900), 0), (Duration::from_millis(3500), 2)] {
      let (url, requests) = start_server_responding(empty_response("503 Service Unavailable", ""));
      let (downloader, waits) = create_downloader_recording_waits();
      let (result, elapsed) = download_before_with(downloader, &url, time_left);
      assert!(result.unwrap_err().to_string().contains("http status: 503"));
      assert!(elapsed < time_left, "{:?}", elapsed);
      assert_eq!(*waits.lock(), super::WAITS_BEFORE_RETRY[..expected_waits]);
      assert_eq!(requests.load(Ordering::SeqCst), expected_waits + 1);
    }
  }

  #[test]
  fn doesnt_wait_when_logging_used_up_the_time_for_it() {
    let (url, requests) = start_server_responding(empty_response("503 Service Unavailable", ""));
    let url = super::Url::parse(&url).unwrap();
    let logger = Arc::new(Logger::new(&LoggerOptions {
      initial_context_name: "kprint".to_string(),
      is_stdout_machine_readable: true,
      log_level: LogLevel::Warn,
    }));
    let (mut downloader, waits) = create_downloader_recording_waits();
    downloader.logger = logger.clone();
    let held_output = logger.hold_output();
    let download = std::thread::spawn(move || {
      let deadline = Instant::now() + Duration::from_millis(1300);
      downloader.download(&url, Some(deadline), None, true).map(|file| file.map(|file| file.content))
    });
    while requests.load(Ordering::SeqCst) == 0 {
      std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(600));
    drop(held_output);
    let err = download.join().unwrap().unwrap_err().to_string();
    assert!(err.contains("http status: 503"), "{}", err);
    assert!(waits.lock().is_empty());
    assert_eq!(requests.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn retries_at_once_when_the_proxy_refuses_to_connect() {
    struct LocalProxyProvider(&'static str);
    impl ProxyProvider for LocalProxyProvider {
      fn get_proxy(&self, _kind: super::AgentKind) -> Option<&'static str> {
        Some(self.0)
      }
    }

    for status in ["407 Proxy Authentication Required", "503 Service Unavailable"] {
      let response = empty_response(status, "");
      let (proxy_url, requests) = start_local_server(move |mut stream| {
        let _ = std::io::BufReader::new(&stream)
          .lines()
          .take_while(|line| line.as_ref().is_ok_and(|line| !line.is_empty()))
          .count();
        let _ = stream.write_all(response);
      });
      let (downloader, waits) = create_downloader_recording_waits();
      let url = super::Url::parse("https://proxied.invalid/schema.json").unwrap();
      let agent = AgentStore {
        agents: Default::default(),
        logger: downloader.logger.clone(),
        no_proxy: NoProxy::from_string(""),
        proxy_url_provider: LocalProxyProvider(proxy_url.to_string().leak()),
        unsafely_ignore_certificates: None,
        resolver: BoundedResolver::system(),
      }
      .get(super::AgentKind::Https, &url)
      .unwrap();
      let deadline = Instant::now() + Duration::from_secs(60);
      let Err(err) = downloader.download_with_retries(&url, deadline, None, true, &agent) else {
        panic!("expected {status} to fail")
      };
      assert!(
        err
          .to_string()
          .contains(&format!("CONNECT proxy failed: proxy server responded {}", &status[..3])),
        "{}",
        err
      );
      assert!(waits.lock().is_empty(), "{status}");
      assert_eq!(requests.load(Ordering::SeqCst), usize::from(super::MAX_RETRIES) + 1, "{status}");
    }
  }

  #[test]
  fn retries_at_once_when_it_may_not_wait() {
    let (url, requests) = start_server_responding(empty_response("503 Service Unavailable", "Retry-After: 5\r\n"));
    let (downloader, waits) = create_downloader_recording_waits();
    assert!(downloader.download(&super::Url::parse(&url).unwrap(), None, None, false).is_err());
    assert!(waits.lock().is_empty());
    assert_eq!(requests.load(Ordering::SeqCst), usize::from(super::MAX_RETRIES) + 1);
  }

  #[test]
  fn doesnt_retry_a_failed_tls_handshake() {
    let (url, connections) = start_local_server(|mut stream| {
      let _ = stream.read(&mut [0; 16 * 1024]);
      let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
      let _ = stream.read_to_end(&mut Vec::new());
    });
    let (downloader, waits) = create_downloader_recording_waits();
    let url = super::Url::parse(&url.replace("http://", "https://")).unwrap();
    assert!(downloader.download(&url, None, None, true).is_err());
    assert!(waits.lock().is_empty());
    assert_eq!(connections.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn retries_a_response_that_was_cut_off() {
    let (url, connections) = start_server_responding(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{");
    let (downloader, waits) = create_downloader_recording_waits();
    assert!(downloader.download(&super::Url::parse(&url).unwrap(), None, None, true).is_err());
    assert_eq!(*waits.lock(), super::WAITS_BEFORE_RETRY);
    assert_eq!(connections.load(Ordering::SeqCst), usize::from(super::MAX_RETRIES) + 1);
  }

  #[test]
  fn default_deadline_bounds_a_missing_final_byte() {
    let (url, connections) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{");
      std::thread::sleep(Duration::from_secs(5));
      let _ = stream.write_all(b"}");
    });
    let mut downloader = create_silent_downloader();
    downloader.request_timeout = Duration::from_millis(500);
    let start = Instant::now();
    let Err(err) = downloader.download(&super::Url::parse(&url).unwrap(), None, None, true) else {
      panic!("expected a timeout")
    };
    let elapsed = start.elapsed();
    assert!(err.to_string().contains(&*url), "{err}");
    assert!(
      gave_up_at(elapsed, downloader.request_timeout) && elapsed < Duration::from_secs(3),
      "{elapsed:?}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn gives_up_on_a_server_that_stops_responding_at_the_deadline() {
    // it accepts the connection and reads the request, then never responds
    let (url, connections) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      std::thread::sleep(Duration::from_secs(60));
    });
    let (result, elapsed) = download_before(&url, Duration::from_millis(500));
    let err = result.unwrap_err().to_string();
    assert!(err.starts_with(&format!("Error downloading {}", url)), "{}", err);
    assert!(gave_up_at(elapsed, Duration::from_millis(500)), "{:?}", elapsed);
    assert!(elapsed < Duration::from_secs(3), "{:?}", elapsed);
    // without retrying once the deadline passed
    assert_eq!(connections.load(Ordering::SeqCst), 1);
  }

  #[test]
  fn gives_up_on_a_response_that_keeps_trickling_in_at_the_deadline() {
    // the response arrives a byte at a time, which mustn't keep the download
    // going past the deadline
    let (url, _) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n");
      while stream.write_all(b" ").is_ok() {
        std::thread::sleep(Duration::from_millis(20));
      }
    });
    let (result, elapsed) = download_before(&url, Duration::from_millis(500));
    assert!(result.is_err());
    assert!(gave_up_at(elapsed, Duration::from_millis(500)), "{:?}", elapsed);
    assert!(elapsed < Duration::from_secs(3), "{:?}", elapsed);
  }

  #[test]
  fn downloads_before_the_deadline() {
    let (url, _) = start_local_server(|mut stream| {
      let mut request = [0; 1024];
      let _ = stream.read(&mut request);
      let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
    });
    let (result, _) = download_before(&url, Duration::from_secs(10));
    assert_eq!(result.unwrap(), Some(b"{}".to_vec()));
  }

  fn start_deno_server() -> Option<OwnedChild> {
    let cert = "-----BEGIN CERTIFICATE-----
MIIC+zCCAeOgAwIBAgIJAOFEwE15PYGsMA0GCSqGSIb3DQEBCwUAMBQxEjAQBgNV
BAMMCWxvY2FsaG9zdDAeFw0yNTAyMDEyMzE3MzFaFw0yNjAyMDEyMzE3MzFaMBQx
EjAQBgNVBAMMCWxvY2FsaG9zdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoC
ggEBAOeJ3ccDrg9MqBblIzEg+3J4DQJP2t1jHLapX/KjFY4tj1M5m9s9tNyRYDOk
4hhrXpWcOBJ3WvAt4MBgeP0rMP84j9CCH54i58SGJ8SZcvDGODjzwBpl1kks7oAT
CyftJlcpyY+oRcAFhKNz1WLLkm6gXiz9zv8KAd+tz9zlALdoafZteYiqSSwC9JpM
rkE908pJGvVkcpXZyQSxtNasB8W8Be3ZDj05z/dOugNtjssQqw3eGZlIFuIHrWmE
qvnz+VELd+14SgxWidf4QTtfvl1PFDbwysGBdu0sGeNnROTS9gILQDeIH4pbhk6z
L+HPAFYEONJuUTkbH+CQVcHw4BsCAwEAAaNQME4wHQYDVR0OBBYEFODfoAzFiSif
wMW//zOVH9cL8y/RMB8GA1UdIwQYMBaAFODfoAzFiSifwMW//zOVH9cL8y/RMAwG
A1UdEwQFMAMBAf8wDQYJKoZIhvcNAQELBQADggEBAEWXZTIvSObeigjVzQVLiu94
7J5e9ab6MCMsEoj0+F5ZoTnPqYyvp7wyTARZXw84xxKMink0MF9PZzQj7QgTaPJf
G44K4GihZIPcSe0dZ9xZ3xdOmZAVG7zG3JLr/z+Ii2QcWfFB+SrqXVMHtXQtpCo7
W+y72MIkho2wTcuZWNB+cPQXZIILVXFMrB+6zLFjg9+TwcBgnAZhmstZqw4E8FZN
DdxDL9/wuh+uAGgx5pLnpL8aeZoIiDl+FiQ3tI3YU/EE6YC0Q6ky1t1psOwsEWyr
p6EkSRnEWbe+XxT71f2xHp1HbA7CZoiQnN4yU3UPQEIfMq3zFJYKnlc9CRmHgns=
-----END CERTIFICATE-----
";
    let key = "-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDnid3HA64PTKgW
5SMxIPtyeA0CT9rdYxy2qV/yoxWOLY9TOZvbPbTckWAzpOIYa16VnDgSd1rwLeDA
YHj9KzD/OI/Qgh+eIufEhifEmXLwxjg488AaZdZJLO6AEwsn7SZXKcmPqEXABYSj
c9Viy5JuoF4s/c7/CgHfrc/c5QC3aGn2bXmIqkksAvSaTK5BPdPKSRr1ZHKV2ckE
sbTWrAfFvAXt2Q49Oc/3TroDbY7LEKsN3hmZSBbiB61phKr58/lRC3fteEoMVonX
+EE7X75dTxQ28MrBgXbtLBnjZ0Tk0vYCC0A3iB+KW4ZOsy/hzwBWBDjSblE5Gx/g
kFXB8OAbAgMBAAECggEBAJeqblS7q1uoOf7tT3USBsN/sf3Osy4LizZ3kjsM6sS8
QUMh3F7rd7p3m82YduXKByX3M5+dATuMwckiKH6luS2lLkdFxVI/yROpUQlt/qWL
Ii7kM/TWulwqi3vnfYpExLWZ0MdCUZYrxyuOZ7uUX7IJaEcOZnYXZwzO/PbUJvj7
tGAOwIDHe9e/FYPbTQSErkbMui5loyloL6K7R/RKQWxcB3iWHNutdceXr8EdwiBw
Ac2LYkt4f+vkm2/8dIfwIwxvjNSBzl/AHYRGJbWbrrP4J7VKJyBn0mdgnPy4+BfM
RJIUJMRrYFCu3GPtC2IvEUsUJk7dVZ+HUxVYEQyXM5ECgYEA9AF1eh+S+WT5TUTI
iSgVUyNg1yFAb6hggCdAH1BmfvwZfWmyLL4WPrjAgSdls88J/HvJWyrLQlhk9Z0U
5JkKuClNYEFwTYmhvMVQ7mFDfsxUfUURvKSOjTaS5iI/z5jGB4R5DrxAgRkgoz3/
KHwi3hOPErrXA57IaCZw+FEeWEMCgYEA8uuFpbyW+hnTvljPHeC0gs1IBLGxCn0m
/AELmFRvTaCwHN/VrOtOU+SsY3f8meS9DRqlcG6aJkxvzRD2QcgOEn0dtP2KTEFC
/sTbolUw9QVP/IujAHpB6pUuCGxELcAYSJmzqpl4pSOG126a84OX/igda3zF51gp
BLWvVeASp0kCgYEAnJP/FdIDF4TDMeFMqi8NmB8guow89CnhWvtU+4M1cpFFriPQ
UUPdtHwMFBT6/2qBZwLsUFNiwX1FtBML4DGRHmJqo7T6YtdJ8X/REldZ35kxMn3L
Bvm1/Eoj9AfQWOAZW6OXp2wIHI/KUNas0QbvvQBiFEvPRCR1R9g7MC2lwk8CgYEA
koWxZVitkEmHyKZ0t0bUWplLuVkcuoDmxNY0kjtLr30e/SueDOEZq8yglpbHDGRG
C+NoqrprzHIKdZynjOIIauqAwqyzgG9U46sF95J/Jyt/JYtsVFtp6v70dywmq5nU
i+X50wsjFCirqsISQJO9WBYGONFX5cTtaOPV0GyJk9ECgYBJtfhIdA+DagWWe0kF
ejEnS6W1Hid3gK0vnDVL6Fws3GXSxifw+XeI+LzOFCHovc6eExWF1qxyRDwi96l3
SUHki7X8yemi+g10U4xJWZcQkbkivDuGLopt87f1BHmy/1O2pFmMwh7+cVQIpm1l
kGUMOx8j0U5fU8eSLECGi0FxBA==
-----END PRIVATE KEY-----
";
    let result = OwnedChild::spawn(
      Command::new("deno")
        .args([
          "eval".to_string(),
          format!("Deno.serve({{ port: 8063, cert: `{cert}`, key: `{key}` }}, req => new Response('Hi'));"),
        ])
        .stderr(Stdio::null())
        .stdout(Stdio::null()),
    );
    match result {
      Ok(child) => Some(child),
      Err(err) => {
        if err.kind() == ErrorKind::NotFound {
          None
        } else {
          panic!("Failed running Deno: {:#}", err);
        }
      }
    }
  }
}
