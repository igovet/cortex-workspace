// Shared in-process peer for both native app startup tests. The result bodies
// follow the recorded store/view-reads fixture and its bridge test.
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    sync::Notify,
};
use workspace_client::frames::{read_frame, write_frame};

#[derive(Clone)]
pub struct Peer {
    calls: Arc<Mutex<Vec<Value>>>,
    projects: Arc<Mutex<Value>>,
    reads: Arc<Value>,
    subscription_closed: Arc<Notify>,
}

impl Peer {
    pub fn new() -> Self {
        let reads: Value = serde_json::from_str(include_str!("store/view-reads.json")).unwrap();
        Self {
            calls: Arc::default(),
            projects: Arc::new(Mutex::new(json!([
                project("fixture-project", "Fixture project"),
                project("other-project", "Other project"),
            ]))),
            reads: Arc::new(reads),
            subscription_closed: Arc::default(),
        }
    }

    pub fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub fn change_projects(&self) {
        *self.projects.lock().unwrap() = json!([project("fixture-project", "Changed")]);
    }

    pub async fn wait_for_close(&self) {
        self.subscription_closed.notified().await;
    }

    pub async fn run(&self, mut stream: impl AsyncRead + AsyncWrite + Unpin) {
        let Ok(request) = read_frame(&mut stream).await else {
            return;
        };
        self.calls.lock().unwrap().push(request.clone());
        let method = request["method"].as_str().unwrap();
        let reply = match method {
            "service.subscribe" | "service.subscribe.code" | "native.history.follow" => {
                json!({"subscribed":true})
            }
            "service.capabilities" => {
                json!({"methods":["machine.call","projects.list","terminal.open","native.board.snapshot"]})
            }
            "projects.list" => self.projects.lock().unwrap().clone(),
            "machine.call" if request["params"] == json!({"op":"overview","params":{}}) => {
                json!({"ok":true,"result":self.reads["overview"]})
            }
            "native.board.snapshot" => self.reads["board"].clone(),
            _ => return, // An unexpected request is retained and fails the call assertions.
        };
        write_frame(
            &mut stream,
            &json!({"jsonrpc":"2.0","id":request["id"],"result":reply}),
        )
        .await
        .unwrap();
        if method == "native.history.follow" {
            write_frame(
                &mut stream,
                &json!({"jsonrpc":"2.0","method":"service.event","params":self.reads["history"]}),
            )
            .await
            .unwrap();
            let _ = stream.read_u8().await;
        } else if method.starts_with("service.subscribe") {
            let _ = stream.read_u8().await;
            self.subscription_closed.notify_one();
        }
    }
}

fn project(id: &str, name: &str) -> Value {
    json!({"projectId":id,"activation":{},"canonicalRoot":format!("/fixture/{id}"),"displayName":name})
}
