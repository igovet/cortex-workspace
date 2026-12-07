//! Validate one-at-a-time conversation follow frames against their request scope.
use serde_json::{json, Value};
use workspace_protocol::read::HistoryFollowRequest;
pub struct FollowScope {
    pub request: HistoryFollowRequest,
    open: bool,
    pending: bool,
}
impl FollowScope {
    pub fn new(request: HistoryFollowRequest) -> Result<Self, &'static str> {
        request.validate()?;
        Ok(Self {
            request,
            open: true,
            pending: false,
        })
    }
    pub fn begin(&mut self) -> Result<(), &'static str> {
        if !self.open || self.pending {
            return Err("history_closed");
        }
        self.pending = true;
        Ok(())
    }
    pub fn close(&mut self) {
        self.open = false;
        self.pending = false;
    }
    pub fn ack(value: &Value) -> Result<(), &'static str> {
        if *value == json!({"jsonrpc":"2.0","id":"history","result":{"subscribed":true}}) {
            Ok(())
        } else {
            Err("history_refused")
        }
    }
    pub fn frame(&mut self, frame: &Value) -> Result<Value, &'static str> {
        if !self.open || !self.pending {
            return Err("history_closed");
        }
        self.pending = false;
        let p = &frame["params"];
        let valid = frame["jsonrpc"] == "2.0"
            && frame["method"] == "service.event"
            && frame.get("id").is_none()
            && matches!(
                p["type"].as_str(),
                Some("native_history_page" | "native_history_resync")
            )
            && p["projectId"] == self.request.project_id
            && p["taskId"] == self.request.task_id
            && p["executionId"] == self.request.execution_id;
        if !valid {
            self.close();
            return Err("history_invalid");
        }
        if p["type"] == "native_history_resync" {
            self.close()
        }
        Ok(p.clone())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_and_resync() {
        let r = HistoryFollowRequest {
            project_id: "p".into(),
            task_id: "t".into(),
            execution_id: "e".into(),
            generation: None,
            cursor: None,
            limit: 10,
        };
        let mut s = FollowScope::new(r).unwrap();
        assert!(s.begin().is_ok());
        assert!(s.begin().is_err());
        let frame = json!({"jsonrpc":"2.0","method":"service.event","params":{"type":"native_history_resync","projectId":"p","taskId":"t","executionId":"e"}});
        assert!(s.frame(&frame).is_ok());
        assert!(s.begin().is_err());
    }
}
