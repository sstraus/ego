use super::*;
use async_tungstenite::{WebSocketStream, tokio::TokioAdapter, tungstenite::Message};
use futures::future::BoxFuture;
use tokio::net::TcpStream;

struct LocalHttp(std::net::SocketAddr);
struct LocalSocket(WebSocketStream<TokioAdapter<TcpStream>>);

fn socket_error(error: async_tungstenite::tungstenite::Error) -> TransportError {
    TransportError::possibly_sent(TransportFailure::Exchange(error.to_string()))
}

impl Http for LocalHttp {
    fn begin_call(&self) -> Box<dyn crate::http::HttpCall> {
        panic!("the idle regression must use WebSocket transport")
    }

    fn open_websocket(
        &self,
        _call: crate::http::PreparedHttpCall,
    ) -> BoxFuture<'static, Result<Box<dyn HttpWebSocket>, TransportError>> {
        let address = self.0;
        Box::pin(async move {
            let tcp = TcpStream::connect(address).await.unwrap();
            let (socket, _) =
                async_tungstenite::tokio::client_async(format!("ws://{address}/"), tcp)
                    .await
                    .unwrap();
            Ok(Box::new(LocalSocket(socket)) as Box<dyn HttpWebSocket>)
        })
    }
}

impl HttpWebSocket for LocalSocket {
    fn send(
        &mut self,
        call: crate::http::PreparedHttpCall,
    ) -> BoxFuture<'_, Result<(), TransportError>> {
        Box::pin(async move {
            let request = call.into_parts().3;
            self.0
                .send(Message::Text(
                    String::from_utf8(request.body().to_vec()).unwrap().into(),
                ))
                .await
                .map_err(socket_error)
        })
    }

    fn receive(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async move {
            match self.0.next().await.transpose().map_err(socket_error)? {
                Some(Message::Text(text)) => Ok(Some(text.as_bytes().to_vec())),
                Some(Message::Close(_)) | None => Ok(None),
                other => panic!("unexpected local frame: {other:?}"),
            }
        })
    }
}

// Catches a completed connection retaining its response ID after the server
// closes it during a tool wait, while preserving short-gap continuation reuse.
#[tokio::test]
async fn idle_server_close_opens_one_fresh_full_request_without_recovery() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (close, close_requested) = tokio::sync::oneshot::channel();
    let (closed, mut close_observed) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let mut close_requested = Some(close_requested);
        let mut closed = Some(closed);
        for count in [2, 1] {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = async_tungstenite::tokio::accept_async(tcp).await.unwrap();
            for _ in 0..count {
                let request = socket.next().await.unwrap().unwrap().into_text().unwrap();
                requests.push(serde_json::from_str::<Value>(&request).unwrap());
                socket
                    .send(Message::Text(
                        json!({
                            "type":"response.completed",
                            "response":{
                                "id":format!("response_{}", requests.len()),
                                "status":"completed",
                                "output":[]
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
            }
            if let Some(close_requested) = close_requested.take() {
                close_requested.await.unwrap();
                socket.send(Message::Close(None)).await.unwrap();
                drop(socket);
                closed.take().unwrap().send(()).unwrap();
            }
        }
        requests
    });
    let url = url::Url::parse(&format!("http://{address}/")).unwrap();
    let profile =
        AdmittedHttpProfile::from_urls("idle-regression", std::slice::from_ref(&url)).unwrap();
    let session = Arc::new(Mutex::new(Session::default()));
    let http: Arc<dyn Http> = Arc::new(LocalHttp(address));
    let session_id = Some(ego_core::event::id::SessionId::new());
    let body = json!({"input":[{"role":"user","content":"hello"}],"store":false,"reasoning":{"effort":"none"}});
    let (failures, observed_failures) = futures::channel::mpsc::unbounded();
    let mut dispatched = Vec::new();
    let mut frame_counts = Vec::new();
    let mut close = Some(close);
    for idle_seconds in [0, 10, 61] {
        if idle_seconds == 61 {
            close.take().unwrap().send(()).unwrap();
            (&mut close_observed).await.unwrap();
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(idle_seconds)).await;
        tokio::time::resume();
        let (response, transport) = tokio::time::timeout(
            Duration::from_secs(3),
            execute(
                session.clone(),
                http.clone(),
                profile.clone(),
                HttpRequest {
                    url: url.clone(),
                    method: crate::http::Method::Post,
                    headers: vec![],
                    body: Some(serde_json::to_vec(&body).unwrap()),
                },
                session_id,
                Quota {
                    provider: "local".into(),
                    credential: "local".into(),
                },
                failures.clone(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        dispatched.push(transport);
        let frames: Vec<_> = response.body.collect().await;
        frame_counts.push(
            frames
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .len(),
        );
    }
    assert_eq!(frame_counts, [1, 1, 1]);
    assert_eq!(
        dispatched,
        [
            CacheTransport::WebSocketFresh,
            CacheTransport::WebSocketContinuation,
            CacheTransport::WebSocketFresh
        ]
    );
    let requests = server.await.unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| (
                request.get("previous_response_id").cloned(),
                request["input"].as_array().unwrap().len()
            ))
            .collect::<Vec<_>>(),
        [(None, 1), (Some(json!("response_1")), 0), (None, 1)]
    );
    drop(failures);
    assert_eq!(observed_failures.collect::<Vec<_>>().await.len(), 0);
}
