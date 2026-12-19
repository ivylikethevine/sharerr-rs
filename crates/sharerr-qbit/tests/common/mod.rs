//! The client builders `adapter.rs` and `webui.rs` share.
#![allow(clippy::expect_used, dead_code)]

use secrecy::SecretString;
use sharerr_qbit::QbitClient;
use sharerr_testkit::mock::{QBIT_API_KEY, base_url};
use url::Url;
use wiremock::MockServer;

/// A key-authenticated client for `server`.
pub fn client(server: &MockServer) -> QbitClient {
    client_at(&base_url(server))
}

/// A key-authenticated client for `base`.
pub fn client_at(base: &Url) -> QbitClient {
    QbitClient::with_api_key(base, SecretString::from(QBIT_API_KEY)).expect("client builds")
}
