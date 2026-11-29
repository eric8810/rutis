//! How this end opens a session on a channel: the handshake every session
//! of rutis-bridge starts with (a [`Session`](super::Session), a link).

use std::sync::Arc;
use std::time::Duration;

use crate::channel::{Channel, PeerId};
use crate::peer::Operations;
use crate::session::rpc::{Connection, Endpoint, SessionOptions};
use crate::session::Error;

/// How this end opens a session: as `local`, expecting a far end (if it
/// names one), declaring capabilities, under the limits the host turns on.
pub(crate) struct Greet<'a> {
    pub(crate) local: PeerId,
    pub(crate) expected: Option<PeerId>,
    pub(crate) declare: &'a [String],
    pub(crate) timeout: Duration,
    pub(crate) options: SessionOptions,
}

/// The endpoint this side opens as `local`: rutis's own capabilities, that
/// it is a full framework node, and `declare`. `sessions.open` uses it to
/// know the size of the greeting a declared channel limit must fit (#1411).
pub(super) fn session_endpoint(
    local: &PeerId,
    expected: Option<PeerId>,
    declare: &[String],
) -> Endpoint {
    let mut endpoint = Endpoint::rust(local.clone());
    endpoint.expected = expected;
    // A rutis endpoint is a full framework node.
    endpoint.capabilities.push("node".into());
    endpoint.capabilities.extend(declare.iter().cloned());
    endpoint
}

impl Greet<'_> {
    /// Open a session on `channel` and wait, at most `timeout`, for the far
    /// end to greet as expected, declaring what the host asked for. On failure
    /// the session is closed, and so it is when this is dropped before it ends
    /// (its channel closed with `Close::Done`).
    pub(crate) async fn open(
        &self,
        channel: Channel,
    ) -> Result<(Connection, Arc<Operations>), Error> {
        let operations = Arc::new(Operations::default());
        let endpoint = session_endpoint(&self.local, self.expected.clone(), self.declare);
        let session =
            Connection::open_with(channel, operations.clone(), endpoint, self.options.clone())?;
        let closing = Closing(Some(session.clone()));
        let ready = tokio::time::timeout(self.timeout, session.ready()).await;
        match ready {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                session.close(error.clone());
                return Err(error);
            }
            Err(_) => {
                let error = Error::Transport("the far end did not greet in time".into());
                session.close(error.clone());
                return Err(error);
            }
        }
        closing.disarm();
        // Not attached here: what this end offers (`link.offers`) is told
        // only once the session is mounted; a greeted session sends nothing.
        Ok((session, operations))
    }
}

/// Closes a session whose handshake did not finish: dropped midway (its
/// caller gone), it ends with its channel.
struct Closing(Option<Connection>);

impl Closing {
    fn disarm(mut self) {
        self.0.take();
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.close(Error::Transport("the handshake was abandoned".into()));
        }
    }
}
