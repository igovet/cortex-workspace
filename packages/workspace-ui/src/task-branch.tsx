import { Show } from "solid-js";
import { I } from "./kit";
import type { TaskView } from "./selectors";

export function taskBranch(view: TaskView): string | undefined {
  if (view.project.hasGit === false) return;
  const selected = view.task.checkoutBranchSelection;
  if (!view.task.executionId && typeof selected === "string" && selected) return selected;
  const branch = view.task.checkoutBranch;
  if (typeof branch === "string" && branch) return branch;
  if (branch === undefined && (view.project.mock || view.task.mock)) {
    return view.task.checkout.branch;
  }
}

export function BranchName(props: { name?: string }) {
  return <Show when={props.name}>{name =>
    <span class="task-branch"><I n="branch" s={12} /><span class="mono trunc" data-tooltip-cut="">{name()}</span></span>
  }</Show>;
}

export function TaskBranch(props: { view?: TaskView }) {
  return <BranchName name={props.view && taskBranch(props.view)} />;
}
