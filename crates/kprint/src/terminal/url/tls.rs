use std::io::Read;
use std::io::Write;
use std::sync::Arc;

use rustls::ClientConfig;
use rustls::ClientConnection;
use rustls::StreamOwned;
use rustls::pki_types::ServerName;
use ureq::Error;
use ureq::unversioned::transport::Buffers;
use ureq::unversioned::transport::ConnectionDetails;
use ureq::unversioned::transport::Connector;
use ureq::unversioned::transport::Either;
use ureq::unversioned::transport::LazyBuffers;
use ureq::unversioned::transport::NextTimeout;
use ureq::unversioned::transport::Transport;
use ureq::unversioned::transport::TransportAdapter;

/// ureq's TLS configuration cannot install our host-scoped certificate verifier.
#[derive(Debug)]
pub(super) struct TlsConnector(pub Option<Arc<ClientConfig>>);

impl<T: Transport> Connector<T> for TlsConnector {
  type Out = Either<T, TlsTransport<T>>;

  fn connect(&self, details: &ConnectionDetails, transport: Option<T>) -> Result<Option<Self::Out>, Error> {
    let transport = transport.ok_or(Error::ConnectionFailed)?;
    if !details.needs_tls() || transport.is_tls() {
      return Ok(Some(Either::A(transport)));
    }
    let config = self.0.as_ref().ok_or(Error::Tls("Missing TLS configuration"))?;
    let host = details.uri.host().ok_or_else(|| Error::BadUri(details.uri.to_string()))?;
    let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host);
    let name = ServerName::try_from(host.to_owned()).map_err(|_| Error::Tls("Invalid TLS server name"))?;
    let mut conn = ClientConnection::new(config.clone(), name).map_err(std::io::Error::other)?;
    let mut sock = TransportAdapter::new(transport, details.current_time.clone());
    let mut timeout = details.timeout;
    if let Some(deadline) = super::REQUEST_DEADLINE.get() {
      timeout.after = ureq::unversioned::transport::time::Duration::Exact((*timeout.after).min(deadline.saturating_duration_since(std::time::Instant::now())));
    }
    sock.set_timeout(timeout);
    conn.complete_io(&mut sock)?;
    Ok(Some(Either::B(TlsTransport {
      buffers: LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size()),
      stream: StreamOwned { conn, sock },
    })))
  }
}

pub(super) struct TlsTransport<T: Transport> {
  buffers: LazyBuffers,
  stream: StreamOwned<ClientConnection, TransportAdapter<T>>,
}

impl<T: Transport> std::fmt::Debug for TlsTransport<T> {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("TlsTransport")
  }
}

impl<T: Transport> Transport for TlsTransport<T> {
  fn buffers(&mut self) -> &mut dyn Buffers {
    &mut self.buffers
  }

  fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
    self.stream.get_mut().set_timeout(timeout);
    self.stream.write_all(&self.buffers.output()[..amount])?;
    Ok(())
  }

  fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
    self.stream.get_mut().set_timeout(timeout);
    let amount = self.stream.read(self.buffers.input_append_buf())?;
    self.buffers.input_appended(amount);
    Ok(amount > 0)
  }

  fn is_open(&mut self) -> bool {
    self.stream.get_mut().get_mut().is_open()
  }

  fn is_tls(&self) -> bool {
    true
  }
}
