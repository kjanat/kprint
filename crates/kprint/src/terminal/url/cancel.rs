//! Dropping a Tokio blocking task does not interrupt ureq. Scope cancellation
//! to the request thread, not the pooled connection, and check between reads.
use std::cell::RefCell;
use std::time::Duration;
use std::time::Instant;

use tokio_util::sync::CancellationToken;
use ureq::Error;
use ureq::unversioned::transport::Buffers;
use ureq::unversioned::transport::ConnectionDetails;
use ureq::unversioned::transport::Connector;
use ureq::unversioned::transport::NextTimeout;
use ureq::unversioned::transport::Transport;

thread_local! {
  static CURRENT: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

pub(super) fn with_token<T>(token: CancellationToken, request: impl FnOnce() -> T) -> T {
  struct Restore(Option<CancellationToken>);
  impl Drop for Restore {
    fn drop(&mut self) {
      CURRENT.set(self.0.take());
    }
  }
  let _restore = Restore(CURRENT.replace(Some(token)));
  request()
}

pub(super) fn current() -> Option<CancellationToken> {
  CURRENT.with_borrow(Clone::clone)
}

fn cancelled() -> Error {
  std::io::Error::other("Download cancelled").into()
}

#[derive(Debug)]
pub(super) struct CancelConnector;

impl<T: Transport> Connector<T> for CancelConnector {
  type Out = CancelTransport<T>;

  fn connect(&self, _: &ConnectionDetails, transport: Option<T>) -> Result<Option<Self::Out>, Error> {
    Ok(transport.map(CancelTransport))
  }
}

#[derive(Debug)]
pub(super) struct CancelTransport<T>(T);

impl<T: Transport> Transport for CancelTransport<T> {
  fn buffers(&mut self) -> &mut dyn Buffers {
    self.0.buffers()
  }

  fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
    if CURRENT.with_borrow(|token| token.as_ref().is_some_and(CancellationToken::is_cancelled)) {
      return Err(cancelled());
    }
    self.0.transmit_output(amount, timeout)
  }

  fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
    let Some(token) = current() else {
      return self.0.await_input(timeout);
    };
    let start = Instant::now();
    loop {
      if token.is_cancelled() {
        return Err(cancelled());
      }
      let remaining = timeout.after.saturating_sub(start.elapsed());
      if remaining.is_zero() {
        return Err(Error::Timeout(timeout.reason));
      }
      let mut slice = timeout;
      slice.after = remaining.min(Duration::from_millis(50)).into();
      match self.0.await_input(slice) {
        Err(Error::Timeout(_)) if *slice.after < remaining => continue,
        result => return result,
      }
    }
  }

  fn is_open(&mut self) -> bool {
    self.0.is_open()
  }

  fn is_tls(&self) -> bool {
    self.0.is_tls()
  }
}
