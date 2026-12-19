use std::sync::Arc;

use tower_lsp::Client;
use tower_lsp::lsp_types::MessageType;
use tower_lsp::lsp_types::Registration;

pub trait ClientTrait: std::fmt::Debug + Send + Sync {
  fn log(&self, message_type: MessageType, message: String);
  fn register(&self, _registrations: Vec<Registration>) {}
}

impl ClientTrait for Client {
  fn log(&self, message_type: MessageType, message: String) {
    let client = self.clone();
    kprint_async_runtime::spawn(async move {
      client.log_message(message_type, &message).await;
    });
  }

  fn register(&self, registrations: Vec<Registration>) {
    let client = self.clone();
    kprint_async_runtime::spawn(async move {
      let _ = client.register_capability(registrations).await;
    });
  }
}

#[derive(Debug, Clone)]
pub struct ClientWrapper(Arc<dyn ClientTrait>);

impl ClientWrapper {
  pub fn new(client: Arc<dyn ClientTrait>) -> Self {
    Self(client)
  }

  pub fn log_info(&self, message: String) {
    self.log(MessageType::INFO, message);
  }

  pub fn register(&self, registrations: Vec<Registration>) {
    self.0.register(registrations);
  }

  fn log(&self, message_type: MessageType, message: String) {
    self.0.log(message_type, message)
  }
}
