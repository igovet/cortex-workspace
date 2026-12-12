/** The owner-facing sentence for a confirmed squash that waits for another task's files.
 *  The screens build it from the record's fields; the service's own sentence is never printed. */
export function queuedMergeText(target: string, holderTitle: string, files: number): string {
  const who = holderTitle.trim();
  if (!who) return `The merge into ${target} will run as soon as the other task releases its files`;
  return `The merge into ${target} will run as soon as «${who}» finishes writing ${files} file${files === 1 ? "" : "s"}`;
}
