//! How requests get to a service. A program can bring its own network stack.

use std::fmt;
use std::sync::Arc;

use http::{Request, Response};

use crate::http::Error;

/// Sends requests. Several can be on their way at the same time, from different threads.
pub trait Transport: Send + Sync {
    /// Sends one request and reads the whole answer, whatever its status. Fails only if there is no
    /// answer. It must
    ///
    /// - check the service's certificate, because the service's time is believed,
    /// - not follow redirects,
    /// - send the path and the query exactly as given, because they are signed,
    /// - give up at some point, but not before 60 seconds: the service holds some answers back
    ///   until there is news.
    fn run(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, String>;
}

/// The transport for a new connection.
pub(crate) type Network = Arc<dyn Transport>;

impl fmt::Debug for dyn Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transport(..)")
    }
}

/// What this library uses unless it is given something else: ureq, with the certificates that the
/// system trusts. Fails if the library was built without it.
pub fn default_transport() -> Result<Arc<dyn Transport>, Error> {
    #[cfg(feature = "ureq")]
    return Ok(Arc::new(with_ureq::Ureq::new()));
    #[cfg(not(feature = "ureq"))]
    return Err(Error::Invalid(
        "this program has to bring its own network stack".to_owned(),
    ));
}

#[cfg(feature = "ureq")]
mod with_ureq {
    use std::time::Duration;

    use ureq::tls::{RootCerts, TlsConfig};

    use super::{Request, Response, Transport};

    /// The longest wait the service offers, and time for the transfer.
    const TIMEOUT: Duration = Duration::from_secs(90);
    /// More than any limit a service can configure.
    const MAX_ANSWER: u64 = 32 << 20;

    pub struct Ureq(ureq::Agent);

    impl Ureq {
        pub fn new() -> Ureq {
            let tls = TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build();
            let agent = ureq::Agent::config_builder()
                .tls_config(tls)
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_connect(Some(Duration::from_secs(15)))
                .timeout_global(Some(TIMEOUT))
                .build()
                .new_agent();
            Ureq(agent)
        }
    }

    impl Transport for Ureq {
        fn run(&self, request: Request<Vec<u8>>) -> Result<Response<Vec<u8>>, String> {
            let (parts, body) = request.into_parts();
            let has_body = matches!(parts.method.as_str(), "POST" | "PUT");
            let answer = if has_body {
                self.0.run(Request::from_parts(parts, body))
            } else {
                self.0.run(Request::from_parts(parts, ()))
            };
            let (parts, mut body) = answer.map_err(|e| e.to_string())?.into_parts();
            let content = body
                .with_config()
                .limit(MAX_ANSWER)
                .read_to_vec()
                .map_err(|e| e.to_string())?;
            Ok(Response::from_parts(parts, content))
        }
    }
}
