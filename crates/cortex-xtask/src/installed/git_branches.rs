//! Exercise a dormant local branch through the installed service and physical desktop input.

use super::input::{Input, DEFAULT_ROLES};
use super::util::*;
use crate::json::Res;
use std::path::Path;

const FILE: &str = "dev-only-acceptance.txt";
const CONTENT: &str = "Committed content from the dormant dev branch";
const COMMIT: &str = "Add dormant dev preview fixture";
const DRAFT: &str = "Installed branch draft fixture";
const BRANCH_CHIP: &str = "Worktree dev";

fn git(root: &Path, args: &[&str]) -> Res<String> {
    let path = root.to_str().ok_or("fixture path must be UTF-8")?;
    let mut command = vec!["git", "-C", path];
    command.extend_from_slice(args);
    Ok(run_ok(&command)?.stdout)
}

pub fn seed(root: &Path) -> Res<()> {
    git(root, &["switch", "-c", "dev"])?;
    write(&root.join(FILE), &format!("{CONTENT}\n"))?;
    git(root, &["add", "--", FILE])?;
    git(
        root,
        &[
            "-c",
            "user.name=Acceptance",
            "-c",
            "user.email=acceptance@example.invalid",
            "commit",
            "-m",
            COMMIT,
        ],
    )?;
    git(root, &["switch", "main"])?;
    Ok(())
}

pub fn check(input: &Input, root: &Path, store: &Path) -> Res<()> {
    let main = git(root, &["rev-parse", "refs/heads/main"])?;
    let dev = git(root, &["rev-parse", "refs/heads/dev"])?;
    let worktrees = git(root, &["worktree", "list", "--porcelain"])?;
    require(
        main != dev
            && !root.join(FILE).exists()
            && !worktrees.contains("branch refs/heads/dev")
            && git(root, &["symbolic-ref", "--short", "HEAD"])?.trim() == "main",
        "fixture requires a distinct dormant dev branch and main checked out",
    )?;

    let project = wait_with("journey project link", 30, || {
        Ok(input.nodes()?.into_iter().find(|node| {
            node.role == "link"
                && (node.name == "journey" || node.name.starts_with("journey "))
                && node.w > 0
                && node.h > 0
        }))
    })?;
    input.click(&project.name, &["link"], false)?;
    input.click("Git", &["page tab", "link"], false)?;
    input.click("Checkout: main", &[], false)?;
    input.click("dev", &["menu item", "push button", "button"], true)?;
    wait("dormant dev commit and file rendered", || {
        Ok(input.has("Browse dev", &["heading"])?
            && input.seen(COMMIT)?
            && input.seen(dev.trim())?
            && input.has(FILE, &DEFAULT_ROLES)?)
    })?;
    input.click(FILE, &[], false)?;
    wait("dormant dev committed file rendered", || {
        input.seen(CONTENT)
    })?;
    input.click("Close", &[], false)?;
    wait("branch preview closed with main still selected", || {
        Ok(!input.has("Browse dev", &["heading"])? && input.has("Checkout: main", &[])?)
    })?;

    input.key("ctrl+n")?;
    input.fill("Describe the task", DRAFT)?;
    wait("local branch picker offered", || {
        input.has("Working branch", &["combo box"])
    })?;
    input.click("Working branch", &["combo box"], false)?;
    input.key("Home")?;
    input.key("Down")?;
    input.key("Return")?;
    wait("existing branch selected in task form", || {
        let nodes = input.nodes()?;
        Ok(nodes
            .iter()
            .any(|node| node.role == "menu item" && node.name == "dev" && node.selected)
            && nodes.iter().any(|node| {
                node.role == "button" && node.name == "Merge into main" && node.w > 0 && node.h > 0
            }))
    })?;
    input.click("Save draft", &[], false)?;
    wait("existing branch draft saved", || {
        Ok(!input.has("Save draft", &[])? && input.find(DRAFT, &["link"], true)?.is_some())
    })?;
    input.click(DRAFT, &["link"], true)?;
    wait("saved task visibly names its existing dev branch", || {
        Ok(input.has(BRANCH_CHIP, &DEFAULT_ROLES)?
            && input
                .find_in(super::input::TASK_COMPOSER, "Start")?
                .is_some())
    })?;

    let draft = super::native::query(
        store,
        "SELECT t.task_id FROM workspace_tasks t JOIN workspace_task_options o USING(task_id)
         WHERE t.execution_id IS NULL AND json_extract(o.options_json,'$.checkout.existingBranch')='dev'",
    )?;
    require(
        !draft.is_empty() && !draft.contains('\n'),
        "expected one saved unstarted dev task",
    )?;
    require(
        git(root, &["worktree", "list", "--porcelain"])? == worktrees
            && git(root, &["rev-parse", "refs/heads/main"])? == main
            && git(root, &["rev-parse", "refs/heads/dev"])? == dev
            && git(root, &["symbolic-ref", "--short", "HEAD"])?.trim() == "main"
            && !root.join(FILE).exists(),
        "branch preview or draft changed Git refs, worktrees or the main checkout",
    )?;
    emit(
        "installed_git_existing_branch",
        vec![
            ("backend", s(&input.backend)),
            ("main_commit", s(main.trim())),
            ("dev_commit", s(dev.trim())),
            ("dev_file", s(FILE)),
            ("draft", s(draft)),
            ("observed_branch_chip", s(BRANCH_CHIP)),
        ],
    );
    Ok(())
}
