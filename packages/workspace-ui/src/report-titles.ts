import { createResource, useContext, type Accessor } from "solid-js";
import { WsContext } from "./ctx";
import type { WorkspaceStore } from "./store";

const reportIdentity = "r_[0-9a-f]{12}";
const exactReportIdentity = new RegExp(`^${reportIdentity}$`);
const displayReportIdentities = /\(\s*`?r_[0-9a-f]{12}`?\s*\)|\[\s*`?r_[0-9a-f]{12}`?\s*\]|`?r_[0-9a-f]{12}`?/gi;

export function reportDisplayTitle(title: string, reportId: string): string | undefined {
  const clean = title === reportId ? "" : title.replace(displayReportIdentities, "").trim();
  return clean
    .replace(/^[\s:;|/–—-]+|[\s:;|/–—-]+$/gu, "")
    .replace(/\s+/gu, " ") || undefined;
}

type ReportLocation = [projectId: string, taskId: string, reportId: string];

export function createReportTitleCache(read: WorkspaceStore["readReportTitle"]) {
  const entries = new Map<string, Promise<string | undefined>>();
  return (key: string) => {
    const cached = entries.get(key);
    if (cached) {
      entries.delete(key);
      entries.set(key, cached);
      return cached;
    }
    const [, taskId, reportId] = JSON.parse(key) as ReportLocation;
    // The title is in the first page's metadata. A hover, dialog, or label never
    // needs whole-document paging to show it.
    const loaded = Promise.resolve().then(() => read(taskId, reportId)).then(
      page => page?.reportId === reportId ? reportDisplayTitle(page.title, reportId) : undefined,
    ).catch(() => undefined).then(title => {
      if (!title && entries.get(key) === loaded) entries.delete(key);
      return title;
    });
    entries.set(key, loaded);
    if (entries.size > 512) entries.delete(entries.keys().next().value!);
    return loaded;
  };
}

const caches = new WeakMap<WorkspaceStore, ReturnType<typeof createReportTitleCache>>();

export function useReportTitle(
  projectId: Accessor<string>,
  taskId: Accessor<string>,
  reportId: Accessor<string | null | undefined>,
): Accessor<string | undefined> {
  const store = useContext(WsContext)?.store;
  if (!store) return () => undefined;
  let cache = caches.get(store);
  if (!cache) {
    cache = createReportTitleCache(store.readReportTitle);
    caches.set(store, cache);
  }
  const key = () => {
    const project = projectId(), task = taskId(), report = reportId();
    return project && task && report && exactReportIdentity.test(report)
      ? JSON.stringify([project, task, report]) : false;
  };
  const [title] = createResource(key, cache);
  return () => key() && title.state === "ready" ? title() : undefined;
}
