//! Matching-gated rpc calls — the client half of the querier-matching
//! law (pinned in `tests/querier_matching.rs`). A [`Caller`] holds one
//! declared querier per exact rpc key; every call awaits the querier's
//! matching status before firing, so the zero-matching-queryables
//! instant-no-reply race cannot happen: matching ⇒ routable. A
//! service absent past the deadline fails fast as
//! [`RpcError::Unavailable`], and the liveliness token stays a
//! *presence display* signal only — rpc readiness is the querier's job.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use zenoh::Session;
use zenoh::bytes::Encoding;
use zenoh::query::{ConsolidationMode, Querier};

use crate::endpoint::{Streaming, Unary};
use crate::error::WireError;

/// Per-call timeout once a matched queryable holds the query.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a call waits for a matching queryable to become routable
/// before failing [`RpcError::Unavailable`]. Route propagation on a
/// fresh link completes in tens of milliseconds; the margin covers a
/// service that is mid-start.
pub const MATCHING_DEADLINE: Duration = Duration::from_secs(2);

/// How an rpc call ended, when it didn't end in a typed reply.
#[derive(Debug)]
#[non_exhaustive]
pub enum RpcError {
    /// The service refused the request.
    Service(WireError),
    /// No service matched the key within [`MATCHING_DEADLINE`].
    Unavailable {
        /// The rpc key no queryable matched.
        key: String,
    },
    /// A service held the query but didn't reply within [`RPC_TIMEOUT`].
    Timeout {
        /// The rpc key the query was sent on.
        key: String,
    },
    /// The query closed without a reply after matching confirmed (the
    /// service dropped mid-call). For a write, the outcome is unknown.
    NoReply {
        /// The rpc key the query was sent on.
        key: String,
    },
    /// The local zenoh session failed the call.
    Transport {
        /// The rpc key the call addressed.
        key: String,
        /// The zenoh failure: declaring the querier, tracking its
        /// matching status, or sending the query.
        source: zenoh::Error,
    },
    /// A reply that isn't the rpc's response type, or an error payload
    /// that isn't a [`WireError`].
    Undecodable {
        /// The rpc key the reply came from.
        key: String,
        /// The JSON decode failure.
        source: serde_json::Error,
    },
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Service(error) => write!(f, "{} ({})", error.message, error.code),
            Self::Unavailable { key } => {
                write!(f, "no rpc service for {key} within {MATCHING_DEADLINE:?}")
            }
            Self::Timeout { key } => write!(f, "rpc {key}: timed out"),
            Self::NoReply { key } => write!(f, "rpc {key}: no reply"),
            Self::Transport { key, .. } => write!(f, "rpc {key}: transport failure"),
            Self::Undecodable { key, .. } => write!(f, "rpc {key}: undecodable reply"),
        }
    }
}

impl std::error::Error for RpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport { source, .. } => Some(source.as_ref()),
            Self::Undecodable { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Matching-gated rpc caller over one zenoh session, addressing one
/// site. Queriers are cached per key, so repeat calls skip
/// declaration and their matching status is already resolved.
///
/// The cache is never evicted: a long-lived client keeps a querier for
/// each verb of each TV it has called, removed TVs included. That's a few
/// dozen at the fleet sizes TisVlay runs, each cheap.
#[derive(Debug)]
pub struct Caller {
    session: Session,
    site: String,
    queriers: Mutex<HashMap<String, Arc<Querier<'static>>>>,
}

impl Caller {
    /// A caller for `site`'s rpc keys over `session`. Declares nothing
    /// up front: each key's querier is declared on its first call.
    pub fn new(session: Session, site: impl Into<String>) -> Self {
        Self {
            session,
            site: site.into(),
            queriers: Mutex::new(HashMap::new()),
        }
    }

    /// One rpc, one typed reply. Matching-gated; re-issued once when
    /// the reply channel closes empty only if `R::REISSUE` (reads) —
    /// a write that minted state before a lost reply must surface as
    /// an error rather than mint twice.
    pub async fn call<R: Unary>(
        &self,
        target: &R::Target,
        request: &R::Request,
    ) -> Result<R::Response, RpcError> {
        let key = R::key(&self.site, target);
        let body = encode(request);
        let querier = self.querier(&key).await?;
        self.await_matching(&querier).await?;
        let bytes = match issue(&querier, &body).await {
            Err(RpcError::NoReply { .. }) if R::REISSUE => {
                self.await_matching(&querier).await?;
                issue(&querier, &body).await?
            }
            outcome => outcome?,
        };
        decode(&key, &bytes)
    }

    /// One rpc, one reply per finding, collected until `R::window`
    /// closes or the service finishes the query. A service still
    /// holding the query at the window's end is no failure once it has
    /// sent a finding: the collection closes with the findings that
    /// arrived, so a slow service reads as a short list. One that sent
    /// nothing by then fails as [`RpcError::Timeout`], so a hung service
    /// never reads as an empty result. A service that finishes the
    /// query with no finding gives the legitimate empty list, never
    /// re-issued. Consolidation is off so same-key replies survive. The
    /// querier is declared per call since its timeout is the window.
    pub async fn call_many<R: Streaming>(
        &self,
        target: &R::Target,
        request: &R::Request,
    ) -> Result<Vec<R::Response>, RpcError> {
        let key = R::key(&self.site, target);
        let querier = self
            .session
            .declare_querier(key.clone())
            .timeout(R::window(request))
            .consolidation(ConsolidationMode::None)
            .await
            .map_err(|source| transport(&key, source))?;
        self.await_matching(&querier).await?;
        let replies = querier
            .get()
            .payload(encode(request))
            .encoding(Encoding::APPLICATION_JSON)
            .await
            .map_err(|source| transport(&key, source))?;
        let mut out = Vec::new();
        while let Ok(reply) = replies.recv_async().await {
            match reply_bytes(&key, reply) {
                Ok(bytes) => out.push(decode(&key, &bytes)?),
                // Zenoh ends a query whose window ran out with its
                // timeout reply, after every reply the service sent. A
                // service that finished the query closes the channel
                // with no such reply, so an empty collection here is a
                // service that said nothing at all.
                Err(RpcError::Timeout { .. }) if !out.is_empty() => break,
                Err(error) => return Err(error),
            }
        }
        Ok(out)
    }

    /// The cached single-reply querier for `key`.
    async fn querier(&self, key: &str) -> Result<Arc<Querier<'static>>, RpcError> {
        if let Some(querier) = self
            .queriers
            .lock()
            .expect("no code panics while the querier cache lock is held, so it is never poisoned")
            .get(key)
        {
            return Ok(Arc::clone(querier));
        }
        let declared = Arc::new(
            self.session
                .declare_querier(key.to_string())
                .timeout(RPC_TIMEOUT)
                .await
                .map_err(|source| transport(key, source))?,
        );
        // A concurrent first call may have raced us; keep whichever
        // landed first so the loser's querier undeclares on drop.
        Ok(Arc::clone(
            self.queriers
                .lock()
                .expect(
                    "no code panics while the querier cache lock is held, so it is never poisoned",
                )
                .entry(key.to_string())
                .or_insert(declared),
        ))
    }

    /// Wait (bounded) until the querier has a matching routable
    /// queryable — the fact liveliness tokens cannot provide, since
    /// token arrival races queryable-route propagation.
    async fn await_matching(&self, querier: &Querier<'static>) -> Result<(), RpcError> {
        let key = querier.key_expr().as_str();
        if status(querier).await?.matching() {
            return Ok(());
        }
        let listener = querier
            .matching_listener()
            .await
            .map_err(|source| transport(key, source))?;
        // Re-check after subscribing: the flip may have landed
        // between the status read and the listener declaration.
        if status(querier).await?.matching() {
            return Ok(());
        }
        tokio::time::timeout(MATCHING_DEADLINE, async {
            while let Ok(status) = listener.recv_async().await {
                if status.matching() {
                    return Ok(());
                }
            }
            Err(transport(key, "matching listener closed".into()))
        })
        .await
        .map_err(|_| RpcError::Unavailable {
            key: key.to_string(),
        })?
    }
}

async fn status(querier: &Querier<'static>) -> Result<zenoh::matching::MatchingStatus, RpcError> {
    querier
        .matching_status()
        .await
        .map_err(|source| transport(querier.key_expr().as_str(), source))
}

/// Issue one query and take its first reply's payload.
async fn issue(querier: &Querier<'static>, body: &[u8]) -> Result<Vec<u8>, RpcError> {
    let key = querier.key_expr().as_str().to_string();
    let replies = querier
        .get()
        .payload(body.to_vec())
        .encoding(Encoding::APPLICATION_JSON)
        .await
        .map_err(|source| transport(&key, source))?;
    match replies.recv_async().await {
        Ok(reply) => reply_bytes(&key, reply),
        // Empty channel close: the query finalized with zero replies.
        // With matching confirmed this is the rare dropped-mid-call
        // case, not the routing race.
        Err(_) => Err(RpcError::NoReply { key }),
    }
}

fn transport(key: &str, source: zenoh::Error) -> RpcError {
    RpcError::Transport {
        key: key.to_string(),
        source,
    }
}

fn encode<T: Serialize + ?Sized>(body: &T) -> Vec<u8> {
    serde_json::to_vec(body)
        .expect("rpc bodies are structs and string-keyed maps, which always encode as JSON")
}

fn decode<T: DeserializeOwned>(key: &str, bytes: &[u8]) -> Result<T, RpcError> {
    serde_json::from_slice(bytes).map_err(|source| RpcError::Undecodable {
        key: key.to_string(),
        source,
    })
}

/// A reply's payload, or the call's failure: the service's
/// [`WireError`], or zenoh's synthetic timeout reply.
fn reply_bytes(key: &str, reply: zenoh::query::Reply) -> Result<Vec<u8>, RpcError> {
    match reply.result() {
        Ok(sample) => Ok(sample.payload().to_bytes().into_owned()),
        Err(err) => {
            let bytes = err.payload().to_bytes();
            match serde_json::from_slice::<WireError>(&bytes) {
                Ok(error) => Err(RpcError::Service(error)),
                // Zenoh's query timeout arrives as a synthetic
                // ReplyError("Timeout"), not a WireError — keep "service
                // slow" distinguishable from a genuine service error. The
                // whole payload, so a newer service's refusal that merely
                // mentions a timeout stays undecodable rather than read as
                // one.
                Err(_) if *bytes == *b"Timeout" => Err(RpcError::Timeout {
                    key: key.to_string(),
                }),
                Err(source) => Err(RpcError::Undecodable {
                    key: key.to_string(),
                    source,
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Caller, RpcError};
    use crate::bootstrap;
    use crate::endpoint::{Rpc, Streaming};

    /// A streaming rpc with a window short enough to outwait.
    struct Findings;

    impl Rpc for Findings {
        type Target = ();
        type Request = ();
        type Response = String;
        const NAME: &'static str = "findings";
        fn key(site: &str, (): &()) -> String {
            format!("tisvlay/{site}/probe/rpc/findings")
        }
    }

    impl Streaming for Findings {
        fn window((): &()) -> Duration {
            Duration::from_millis(300)
        }
    }

    /// What the probe service does with each query.
    #[derive(Clone, Copy)]
    enum Service {
        /// Sends one finding, then holds the query open past its window.
        SendsThenHolds,
        /// Holds the query open past its window, sending nothing.
        Holds,
        /// Finishes the query at once with no finding.
        Finishes,
    }

    /// A caller for the probe site, with the directory of its socket.
    async fn probe(service: Service) -> (Caller, tempfile::TempDir) {
        // Under /tmp, for the same reason as bootstrap's socket test.
        let dir = tempfile::Builder::new()
            .prefix("tv")
            .tempdir_in("/tmp")
            .expect("create a temp dir under /tmp");
        let socket = dir.path().join("hub.sock");
        let server = zenoh::open(bootstrap::peer_config(&socket).unwrap())
            .await
            .unwrap();
        let queryable = server
            .declare_queryable(Findings::key("t", &()))
            .await
            .unwrap();
        tokio::spawn(async move {
            // The session serves for as long as the task runs, and a
            // query kept here stays open past its window.
            let _server = server;
            let mut open = Vec::new();
            while let Ok(query) = queryable.recv_async().await {
                match service {
                    Service::SendsThenHolds => {
                        let finding = serde_json::to_vec("first").unwrap();
                        query
                            .reply(query.key_expr().clone(), finding)
                            .await
                            .unwrap();
                        open.push(query);
                    }
                    Service::Holds => open.push(query),
                    Service::Finishes => drop(query),
                }
            }
        });

        let client = zenoh::open(bootstrap::client_config(&socket).unwrap())
            .await
            .unwrap();
        (Caller::new(client, "t"), dir)
    }

    /// A service that sent a finding and still holds the query when the
    /// window closes costs the caller nothing it already has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_that_closes_on_an_open_query_keeps_what_arrived() {
        let (caller, _dir) = probe(Service::SendsThenHolds).await;
        let found = caller.call_many::<Findings>(&(), &()).await.unwrap();
        assert_eq!(found, ["first"]);
    }

    /// A service that holds the query and says nothing is a failed call,
    /// not a scan that found nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_that_closes_with_no_reply_is_a_timeout() {
        let (caller, _dir) = probe(Service::Holds).await;
        let error = caller.call_many::<Findings>(&(), &()).await.unwrap_err();
        assert!(matches!(error, RpcError::Timeout { .. }), "{error:?}");
    }

    /// A service that finishes the query with no finding has answered:
    /// the result is the empty list, and it comes before the window
    /// closes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_finished_with_no_finding_is_an_empty_result() {
        let (caller, _dir) = probe(Service::Finishes).await;
        let window = Findings::window(&());
        let found = tokio::time::timeout(window, caller.call_many::<Findings>(&(), &()))
            .await
            .expect("a finished query ends the call before its window does")
            .unwrap();
        assert!(found.is_empty(), "{found:?}");
    }
}
