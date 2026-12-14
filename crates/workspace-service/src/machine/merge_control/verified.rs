//! A verification-bound local merge. The repository lock spans the final
//! observation, durable intent, commit, and readback, including on restart.
use super::*;

impl MergeTask<'_> {
    async fn staged(&self, merge: &Value, git: &mut git::Git) -> Result<Option<Value>> {
        let marker = super::super::pull_handoff::marker(self.checkout, git).await?;
        if !same_task_operation(merge, &marker)
            || task_merge::observe(self.checkout, merge, git).await?
                != task_merge::Observed::Stopped
            || integration::conflicts::has_unmerged(self.checkout, git).await?
            || !git
                .success(self.checkout, &["diff", "--quiet", "--"])
                .await?
            || !git
                .success(self.checkout, &["diff", "--cached", "--check"])
                .await?
            || !git
                .bytes(
                    self.checkout,
                    &["ls-files", "--others", "--exclude-standard", "-z"],
                )
                .await?
                .is_empty()
        {
            return Ok(None);
        }
        let index = git
            .bytes(self.checkout, &["ls-files", "--stage", "-z"])
            .await?;
        let (digest, _) = crate::native_effects::observe_result_checkout(self.checkout.to_owned())
            .await
            .map_err(|_| task_merge::unsafe_merge())?;
        if super::super::pull_handoff::marker(self.checkout, git).await? != marker
            || git
                .bytes(self.checkout, &["ls-files", "--stage", "-z"])
                .await?
                != index
        {
            return Ok(None);
        }
        Ok(Some(json!({"digest":digest,"marker":marker,
            "index":super::super::files::revision(&index),
            "conflict":merge["conflictId"],"handoff":super::super::files::revision(merge["handoff"].to_string().as_bytes()),
            "source":merge["sourceRevision"],"target":merge["targetRevision"],"branch":merge["into"]})))
    }

    pub(crate) async fn verification_witness(&self, request: &str) -> Result<Option<Value>> {
        if self.continuation(request, None).await?.is_none() {
            return Ok(None);
        }
        let _repo = self.lock()?;
        let record = self.record()?;
        let merge = &record["merge"];
        if merge["handoff"]["runtimeRequestId"] != request
            || merge["handoff"]["state"] != "active"
            || merge["pull"] == true
            || record["conflict"] != "resolving"
            || record["archive"].is_object()
        {
            return Ok(None);
        }
        let mut git = git::Git::new();
        self.path(&record, &mut git).await?;
        self.staged(merge, &mut git).await
    }

    pub(crate) async fn finish_verified(&self, proof: &Value) -> Result<Option<String>> {
        let _repo = self.lock()?;
        let mut record = self.record()?;
        let merge = &record["merge"];
        let seal = &proof["staged"];
        if merge["pull"] == true
            || record["archive"].is_object()
            || merge["conflictId"] != seal["conflict"]
            || merge["sourceRevision"] != seal["source"]
            || merge["targetRevision"] != seal["target"]
            || merge["into"] != seal["branch"]
            || merge["handoff"]["executionId"] != self.execution
        {
            return Ok(None);
        }
        let mut git = git::Git::new();
        self.path(&record, &mut git).await?;
        let (tree, revision) = if merge["verifiedCommit"].is_object() {
            // Even a hook failure may have caused side effects. An interrupted
            // attempt can only be observed, never committed a second time.
            if merge["verifiedCommit"]["proof"] != *proof {
                return Ok(None);
            }
            let task_merge::Observed::Completed(head) =
                task_merge::observe(self.checkout, merge, &mut git).await?
            else {
                return Ok(None);
            };
            (merge["verifiedCommit"]["tree"].clone(), head)
        } else {
            let queued = product(self.state, self.project)?["messages"]
                .as_array()
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["taskId"] == self.binding.draft
                            && matches!(row["delivery"].as_str(), Some("queued" | "sending"))
                    })
                });
            if queued
                || proof["epoch"] != self.binding.owner.epoch
                || merge["finished"] != false
                || merge["gitState"] != "stopped"
                || record["conflict"] != "resolving"
                || merge["handoff"]["state"] != "active"
                || self.staged(merge, &mut git).await?.as_ref() != Some(seal)
            {
                return Ok(None);
            }
            let tree = json!(git.out(self.checkout, &["write-tree"]).await?.trim());
            let index = git
                .bytes(self.checkout, &["ls-files", "--stage", "-z"])
                .await?;
            if seal["index"] != super::super::files::revision(&index)
                || super::super::pull_handoff::marker(self.checkout, &mut git).await?
                    != seal["marker"]
            {
                return Ok(None);
            }
            let mut intent = record.clone();
            intent["merge"]["verifiedCommit"] = json!({"proof":proof,"tree":tree});
            intent["merge"]["gitState"] = json!("unknown");
            intent["merge"]["handoff"]["state"] = json!("unknown");
            intent["conflict"] = json!("failed");
            self.save(&intent)?;
            let mut attempted = false;
            let head = task_merge::complete(
                self.checkout,
                merge,
                &mut git,
                task_merge::Observed::Stopped,
                &mut attempted,
            )
            .await?;
            record = intent;
            (tree, head)
        };
        if git
            .out(self.checkout, &["rev-parse", "--verify", "HEAD^{tree}"])
            .await?
            .trim()
            != tree.as_str().unwrap_or("")
            || task_merge::observe(self.checkout, &record["merge"], &mut git).await?
                != task_merge::Observed::Completed(revision.clone())
        {
            return Err(task_merge::unsafe_merge());
        }
        if record["merge"]["finished"] != true {
            record["merge"]["handoff"]["state"] = json!("completed");
            task_merge::finished(
                &mut record,
                revision.clone(),
                "cortex",
                json!({"task":self.binding.task,"revision":proof["revision"]}),
            );
            self.save(&record)?;
        }
        Ok(Some(revision))
    }
}
