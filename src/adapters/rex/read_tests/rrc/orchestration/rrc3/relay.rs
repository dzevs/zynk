use super::*;
use crate::bridge::wire::{Request, Response};

#[derive(Clone, Copy)]
pub(super) enum Hold {
    Resolve,
    Outcome,
    LostOutcome,
    Refused,
}

// Forward Hello and Resolve to the real destination. For Outcome, forward
// its one Submit too and retain the on-wire result until the test releases it.
pub(super) struct Relay {
    _paths: (TestTempDir, TestTempDir),
    pub(super) held: oneshot::Receiver<()>,
    pub(super) release: oneshot::Sender<()>,
    pub(super) traffic: tokio::task::JoinHandle<usize>,
    pub(super) server:
        tokio::task::JoinHandle<Result<crate::bridge::channel::Announcement, SendError>>,
}

impl Relay {
    pub(super) async fn new(pair: &Pair, hold: Hold) -> (link::CarrierSocket, Self) {
        let (origin_path, origin, mut client) = pair.sockets().await;
        let (server_path, mut upstream, server_socket) = pair.sockets().await;
        let engine = pair.other.clone();
        let context = pair.other_context.clone();
        let limit = Instant::now() + Duration::from_secs(20);
        let server =
            tokio::spawn(async move { engine.serve_peer(server_socket, context, limit).await });
        let (waiting, held) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let traffic = tokio::spawn(async move {
            let hello = client.read_request(limit).await.unwrap();
            assert!(matches!(&hello, Request::Hello(_)));
            upstream.write_request(&hello, limit).await.unwrap();
            let welcome = upstream.read_response(limit).await.unwrap();
            assert!(matches!(&welcome, Response::Hello(_)), "{welcome:?}");
            client.write_response(&welcome, limit).await.unwrap();

            let resolve = client.read_request(limit).await.unwrap();
            assert!(matches!(&resolve, Request::Resolve { .. }));
            upstream.write_request(&resolve, limit).await.unwrap();
            let resolved = upstream.read_response(limit).await.unwrap();
            assert!(
                matches!(&resolved, Response::Resolved { .. }),
                "{resolved:?}"
            );
            let (response, issued) = match hold {
                Hold::Resolve => (resolved, 0),
                Hold::Outcome | Hold::LostOutcome | Hold::Refused => {
                    client.write_response(&resolved, limit).await.unwrap();
                    let submit = client.read_request(limit).await.unwrap();
                    assert!(matches!(&submit, Request::Submit { .. }));
                    match hold {
                        Hold::Outcome | Hold::LostOutcome => {
                            upstream.write_request(&submit, limit).await.unwrap();
                            let result = upstream.read_response(limit).await.unwrap();
                            assert!(matches!(&result, Response::Outcome(receipt)
                                if receipt.result["delivery_status"] == "submitted"));
                            (result, 1)
                        }
                        Hold::Refused => (
                            Response::Refused(SendError {
                                code: "backend_unavailable".into(),
                                message: "owned destination refused before admission".into(),
                                context: Some(json!({"effect":"not_submitted",
                                "rex_operation":"block.method","rex_scope":"local"})),
                            }),
                            1,
                        ),
                        Hold::Resolve => unreachable!(),
                    }
                }
            };
            waiting.send(()).unwrap();
            proceed.await.unwrap();
            if matches!(hold, Hold::LostOutcome) {
                return issued;
            }
            client.write_response(&response, limit).await.unwrap();
            if issued == 0 {
                if let Ok(next) = client.read_request(limit).await {
                    assert!(matches!(next, Request::Submit { .. }), "{next:?}");
                    return 1;
                }
            }
            issued
        });
        (
            origin,
            Self {
                _paths: (origin_path, server_path),
                held,
                release,
                traffic,
                server,
            },
        )
    }
}
