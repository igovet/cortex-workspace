import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ComposerStatus, sentenceCase, stateWords } from "../src/composer-status";

let dispose: (() => void) | undefined;
afterEach(() => { dispose?.(); dispose = undefined; document.body.innerHTML = ""; });
const mount = (ui: () => any) => { const holder = document.body.appendChild(document.createElement("div")); dispose = render(ui, holder); return holder; };

describe("composer status capsule", () => {
  it("normalizes a shouting objective to sentences and leaves normal text alone", () => {
    expect(sentenceCase("OBSERVATION ONLY. CHECK THE CI RUN AND REPORT.")).toBe("Observation only. Check the CI run and report.");
    expect(sentenceCase("Check the build and report.")).toBe("Check the build and report.");
    expect(sentenceCase("API")).toBe("API");
  });
  it("states the words after the who in lower case", () => {
    expect(stateWords("Waiting for external job")).toBe("waiting for external job");
    expect(stateWords("CI failed")).toBe("CI failed");
  });
  it("shows who, what and time on one line, the objective as a tooltip and the counters on the right", () => {
    const h = mount(() => <ComposerStatus tone="external" who="DevOps investigator" what="waiting for external job" time="next check in 2 min"
      objective="OBSERVATION ONLY. WATCH THE RELEASE JOB." counters={<button class="ws-team-all">1 of 165</button>} />);
    const lead = h.querySelector(".mc-status-lead")!;
    expect(lead.textContent).toBe("DevOps investigator · waiting for external jobnext check in 2 min");
    expect(lead.getAttribute("data-tooltip")).toBe("Observation only. Watch the release job.");
    expect(lead.querySelector(".mc-status-dot")?.getAttribute("data-tone")).toBe("external");
    expect(h.querySelector(".mc-status-counters .ws-team-all")?.textContent).toBe("1 of 165");
    expect(h.querySelector(".mc-status-time")?.classList.contains("tnum")).toBe(true);
  });
  it("is a button that acts when it has an action, and opens the objective instead on a phone", () => {
    const go = vi.fn();
    const desktop = mount(() => <ComposerStatus tone="working" who="Reviewer" what="working" objective="Review it." onLead={go} />);
    (desktop.querySelector("button.mc-status-lead") as HTMLButtonElement).click();
    expect(go).toHaveBeenCalledOnce();
    dispose?.(); document.body.innerHTML = "";
    const phone = mount(() => <ComposerStatus phone tone="working" who="Reviewer" what="working" objective="Review it." onLead={go} />);
    const lead = phone.querySelector("button.mc-status-lead")!;
    expect(lead.getAttribute("popovertarget")).toBeTruthy();
    (lead as HTMLButtonElement).click();
    expect(go).toHaveBeenCalledOnce();
  });
  it("updates its words in place when the state changes", () => {
    const [what, setWhat] = createSignal("working");
    const h = mount(() => <ComposerStatus tone="working" who="Coordinator" what={what()} />);
    const before = h.querySelector(".mc-status-words");
    setWhat("paused");
    expect(h.querySelector(".mc-status-what")?.textContent).toBe("paused");
    expect(h.querySelector(".mc-status-words")).toBe(before);
  });

  it("shows a working/waiting flip only once it holds, so the capsule never flickers", () => {
    vi.useFakeTimers();
    try {
      const [tone, setTone] = createSignal<"working" | "waiting" | "error">("working");
      const h = mount(() => <ComposerStatus tone={tone()} who="Builder" what={tone() === "waiting" ? "waiting for memory" : "working"} />);
      const dot = () => h.querySelector(".mc-status-dot")?.getAttribute("data-tone");
      // A change to waiting shows at once; a change back to working is held until it lasts.
      setTone("waiting");
      expect(dot()).toBe("waiting");
      setTone("working"); vi.advanceTimersByTime(1000);
      expect(dot()).toBe("waiting");
      setTone("waiting"); vi.advanceTimersByTime(3000);
      expect(dot()).toBe("waiting");
      setTone("working"); vi.advanceTimersByTime(1500);
      expect(dot()).toBe("waiting");
      vi.advanceTimersByTime(1000);
      expect(dot()).toBe("working");
      setTone("waiting");
      expect(h.querySelector(".mc-status-what")?.textContent).toBe("waiting for memory");
      setTone("error");
      expect(dot()).toBe("error");
    } finally { vi.useRealTimers(); }
  });
});

describe("composer status capsule shape", () => {
  it("is one pill inside a measuring wrapper and shows a pause icon instead of a dot when paused", () => {
    const h = mount(() => <ComposerStatus tone="paused" who="Paused" what="last step: Reviewer" />);
    expect(h.querySelector(".mc-status > .mc-status-pill")).not.toBeNull();
    expect(h.querySelector(".mc-status-dot")).toBeNull();
    expect(h.querySelector(".mc-status-pause")).not.toBeNull();
    expect(h.querySelector(".mc-status-words")?.textContent).toBe("Paused \u00b7 last step: Reviewer");
  });
});
