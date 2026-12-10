// Shared in-process peer for both native app startup tests. The result bodies
// follow the recorded store/view-reads fixture and its bridge test.
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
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
    disconnect: Arc<Notify>,
    refuse_projects: Arc<AtomicBool>,
    held_boards: Option<Arc<tokio::sync::Semaphore>>,
    board_arrived: Arc<Notify>,
    held_settings: Option<Arc<tokio::sync::Semaphore>>,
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
            disconnect: Arc::default(),
            refuse_projects: Arc::default(),
            held_boards: None,
            board_arrived: Arc::default(),
            held_settings: None,
        }
    }

    /// Settings reads (`config.read`) wait for a permit of the returned gate before
    /// they are answered.
    #[allow(dead_code)]
    pub fn hold_settings(&mut self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.held_settings = Some(gate.clone());
        gate
    }

    #[allow(dead_code)]
    pub fn hold_boards(&mut self, count: usize) -> Arc<tokio::sync::Semaphore> {
        *self.projects.lock().unwrap() = Value::Array(
            (0..count)
                .map(|n| project(&format!("held-{n:02}"), "Held project"))
                .collect(),
        );
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.held_boards = Some(gate.clone());
        gate
    }

    #[allow(dead_code)]
    pub async fn wait_for_boards(&self, count: usize) {
        while self
            .calls()
            .iter()
            .filter(|call| call["method"] == "native.board.snapshot")
            .count()
            < count
        {
            self.board_arrived.notified().await;
        }
    }

    pub fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub fn change_projects(&self) {
        *self.projects.lock().unwrap() = json!([project("fixture-project", "Changed")]);
    }

    #[allow(dead_code)]
    pub fn disconnect(&self) {
        self.disconnect.notify_one();
    }

    #[allow(dead_code)]
    pub fn refuse_projects(&self, refuse: bool) {
        self.refuse_projects.store(refuse, Ordering::SeqCst);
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
            "projects.list"
                if self.refuse_projects.load(Ordering::SeqCst)
                    && self
                        .calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|call| call["method"] == method)
                        .count()
                        == 2 =>
            {
                // The subscription handshake's first list still succeeds.
                Value::Null
            }
            "projects.list" => self.projects.lock().unwrap().clone(),
            "machine.call" if request["params"] == json!({"op":"overview","params":{}}) => {
                json!({"ok":true,"result":self.reads["overview"]})
            }
            "machine.call" if request["params"]["op"] == "config.read" => {
                if let Some(gate) = &self.held_settings {
                    gate.acquire().await.unwrap().forget();
                }
                json!({"ok":true,"result":{"config":{"fixture":true}}})
            }
            "native.board.snapshot"
                if self.held_boards.is_some()
                    || request["params"]["projectId"] == "other-project" =>
            {
                if let Some(gate) = &self.held_boards {
                    self.board_arrived.notify_one();
                    gate.acquire().await.unwrap().forget();
                }
                let mut board = self.reads["board"].clone();
                board["projection"]["projectId"] = request["params"]["projectId"].clone();
                board["projection"]["data"]["value"]["items"] = json!([]);
                board["boardProduct"] = json!({"tasks": {}, "sprints": []});
                board
            }
            "native.board.snapshot" => self.reads["board"].clone(),
            _ => return, // An unexpected request is retained and fails the call assertions.
        };
        let response = if method == "projects.list" && reply.is_null() {
            json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32000,"message":"Project registry refused"}})
        } else {
            json!({"jsonrpc":"2.0","id":request["id"],"result":reply})
        };
        write_frame(&mut stream, &response).await.unwrap();
        if method == "native.history.follow" {
            write_frame(
                &mut stream,
                &json!({"jsonrpc":"2.0","method":"service.event","params":self.reads["history"]}),
            )
            .await
            .unwrap();
            let _ = stream.read_u8().await;
        } else if method.starts_with("service.subscribe") {
            tokio::select! {
                _ = stream.read_u8() => self.subscription_closed.notify_one(),
                _ = self.disconnect.notified() => {}
            }
        }
    }
}

fn project(id: &str, name: &str) -> Value {
    json!({"projectId":id,"activation":{},"canonicalRoot":format!("/fixture/{id}"),"displayName":name})
}
