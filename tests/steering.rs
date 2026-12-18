//! Use a controlled WebSocket peer to distinguish steering accepted during a response from
//! input the agent must send on the next request.

use frabhand::{
    agent::{Agent, Steering},
    auth,
    config::{Auth, Config, Settings, SteeringSetting},
    session::Session,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{Message, handshake::server::Request},
};

type WebSocket = WebSocketStream<tokio::net::TcpStream>;

async fn read(socket: &mut WebSocket) -> Value {
    let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
        panic!("expected text")
    };
    serde_json::from_str(&text).unwrap()
}

async fn event(socket: &mut WebSocket, ev: Value) {
    socket
        .send(Message::Text(ev.to_string().into()))
        .await
        .unwrap();
}

fn done(reply: &str) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1},
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":reply}]}]}})
}

#[tokio::test]
async fn accepted_steer_is_recorded_in_order_and_rejected_steer_sent_on_followup() {
    timeout(Duration::from_secs(10), async {
        let ready = Arc::new(Notify::new());
        let test_ready = ready.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let mock = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = accept_hdr_async(stream, |request: &Request, response| {
                    assert_eq!(request.uri().path(), "/v1/responses");
                    Ok(response)
                }).await.unwrap();
                let request = read(&mut socket).await;
                assert_eq!(request["type"], "response.create");
                assert!(request.get("stream").is_none());
                let input = request["input"].as_array().unwrap();
                if input.len() > 1 {
                    assert_eq!(input.last().unwrap()["content"][0]["text"], "keep rejected");
                    event(&mut socket, done("followup complete")).await;
                    return;
                }
                event(&mut socket, json!({"type":"response.created","response":{"id":"first"}})).await;
                event(&mut socket, json!({"type":"response.output_text.delta","delta":"partial"})).await;
                ready.notify_one();
                assert_eq!(read(&mut socket).await,
                    json!({"type":"response.steer","previous_response_id":"first","input":"take accepted"}));
                assert_eq!(read(&mut socket).await["input"], "keep rejected");
                event(&mut socket, json!({"type":"response.steer.accepted"})).await;
                event(&mut socket, json!({"type":"response.steer.failed"})).await;
                event(&mut socket, done("first reply")).await;
                event(&mut socket, json!({"type":"response.created","response":{"id":"second"}})).await;
                event(&mut socket, done("continued")).await;
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let config = Config::new(Settings::default(), Settings {
            api_base: Some(base), auth: Some(Auth::None), mid_turn_steering: Some(SteeringSetting::Set(true)),
            ..Settings::default()
        }, false).unwrap();
        let (send, steering) = Steering::interactive(&config);
        let session = Session::create(temp.path(), temp.path().to_owned(), config).unwrap();
        let http = auth::client().unwrap();
        let mut agent = Agent { session, store: auth::Store::new(temp.path(), http.clone()), http };
        let task = tokio::spawn(async move {
            let mut partial = String::new();
            let mut displayed = Vec::new();
            let observe = |event: Value| {
                match event["type"].as_str() {
                    Some("text" | "steer_saved") => displayed.push(event),
                    Some("text_delta") => partial.push_str(event["text"].as_str().unwrap()),
                    _ => (),
                }
            };
            agent.run_steerable(Some(("initial", &[])), observe, std::future::pending(), steering).await.unwrap();
            assert_eq!(partial, "partial");
            assert_eq!(displayed, [
                json!({"type":"text", "text":"first replycontinued", "steers":[["first reply".len(), 0]]}),
                json!({"type":"steer_saved", "count":1}),
                json!({"type":"text", "text":"followup complete"}),
            ]);
            agent.session.items
        });
        test_ready.notified().await;
        send.send("take accepted".into()).await.unwrap();
        send.send("keep rejected".into()).await.unwrap();
        let items = task.await.unwrap();
        let text: Vec<_> = items.iter().filter(|item| item["role"] != "developer")
            .map(|item| frabhand::instructions::user_text(item["content"][0]["text"].as_str().unwrap())).collect();
        assert_eq!(text, ["initial", "first reply", "take accepted", "continued", "keep rejected", "followup complete"]);
        mock.await.unwrap();
    }).await.unwrap();
}
