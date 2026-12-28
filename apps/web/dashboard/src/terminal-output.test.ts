import { describe, expect, it } from "vitest";
import { HIDDEN_LIMIT, KEPT_LIMIT, TerminalOutput, WAITING_LIMIT } from "./terminal-output.js";

/** A screen that draws only when it is told to, and gives up as xterm does. */
function screen() {
  const waiting: Array<{ data: Uint8Array; drawn: () => void }> = [];
  let text = "";
  let queued = 0;
  let most = 0;
  const draw = (count = Number.POSITIVE_INFINITY) => {
    for (let n = 0; n < count && waiting.length > 0; n += 1) {
      const next = waiting.shift();
      if (!next) return;
      queued -= next.data.length;
      text += new TextDecoder().decode(next.data);
      next.drawn();
    }
  };
  return {
    write: (data: Uint8Array, drawn: () => void) => {
      if (queued > 50_000_000) throw new Error("write data discarded");
      queued += data.length;
      most = Math.max(most, queued);
      waiting.push({ data, drawn });
    },
    draw,
    text: () => text,
    most: () => most,
  };
}

const FRAME = 12 * 1024;
const frame = (n: number) => `${String(n).padStart(9, "0")}\n`.repeat(FRAME / 10).slice(0, FRAME);

describe("terminal output on its way to the screen", () => {
  it("is drawn in its order, and says where it is once it is drawn", () => {
    const view = screen();
    const drawn: number[] = [];
    const output = new TerminalOutput(
      view,
      () => false,
      (position) => drawn.push(position),
    );
    output.show("one ", 10);
    output.show("two ");
    output.show("three", 30);
    expect(drawn).toEqual([]);
    view.draw(1);
    expect(drawn).toEqual([10]);
    view.draw();
    expect(view.text()).toBe("one two three");
    expect(drawn).toEqual([10, 30]);
  });

  it.each([
    { hidden: false, limit: WAITING_LIMIT },
    { hidden: true, limit: HIDDEN_LIMIT },
  ])("keeps the end of far more than is drawn, and says what is missing: %o", (page) => {
    const { hidden, limit } = page;
    const view = screen();
    const drawn: number[] = [];
    const output = new TerminalOutput(
      view,
      () => hidden,
      (position) => drawn.push(position),
    );
    const frames = 10_000; // About 120 MB, with nobody drawing.
    for (let n = 1; n <= frames; n += 1) output.show(frame(n), n);
    output.show("[process exited]");
    expect(view.most()).toBeLessThanOrEqual(limit);
    view.draw();

    const text = view.text();
    expect(text.endsWith(`${frame(frames)}[process exited]`)).toBe(true);
    const [notice, megabytes] = /\[([\d.]+) MB of output not shown/.exec(text) ?? [];
    expect(notice).toBeDefined();
    const size = (part: string) => new TextEncoder().encode(part).length;
    const [before = "", after = ""] = text.split(
      `\x18\x1b[0m\r\n\x1b[90m${notice}: it came faster than this page could draw it]\x1b[0m\r\n`,
    );
    expect(size(before)).toBeGreaterThan(limit - FRAME);
    expect(size(after)).toBeGreaterThan(KEPT_LIMIT - FRAME);
    expect(size(before) + size(after) + Number(megabytes) * 1e6).toBeCloseTo(
      frames * FRAME + size("[process exited]"),
      -6,
    );
    // Whoever waits for the last position gets it, and never one twice.
    expect(drawn.at(-1)).toBe(frames);
    expect(drawn).toEqual([...new Set(drawn)].sort((a, b) => a - b));
  });

  it("goes on in order while the screen catches up again and again", () => {
    const view = screen();
    let hidden = false;
    const output = new TerminalOutput(
      view,
      () => hidden,
      () => {},
    );
    let last = 0;
    for (let round = 0; round < 6; round += 1) {
      hidden = round % 3 === 1;
      for (let n = 0; n < 2_000; n += 1) {
        last += 1;
        output.show(`${last}\n${" ".repeat(FRAME)}`);
      }
      view.draw(round % 2 ? Number.POSITIVE_INFINITY : 700);
    }
    view.draw();
    const numbers = [...view.text().matchAll(/^ *(\d+)$/gm)].map((match) => Number(match[1]));
    expect(numbers.at(-1)).toBe(last);
    expect(numbers).toEqual([...numbers].sort((a, b) => a - b));
    // Nothing waits any more, so the next output is drawn at once.
    output.show("prompt $ ");
    view.draw(1);
    expect(view.text().endsWith("prompt $ ")).toBe(true);
  });

  describe("with output missing", () => {
    function watched() {
      const view = screen();
      const missed: string[] = [];
      const output = new TerminalOutput(
        view,
        () => false,
        () => {},
        () => missed.push(view.text()),
      );
      return { view, missed, output };
    }

    it("says so once, when the end of it is drawn", () => {
      const { view, missed, output } = watched();
      for (let n = 1; n <= 3_000; n += 1) output.show(frame(n));
      output.show("the end");
      expect(missed).toEqual([]);
      view.draw();
      expect(missed).toHaveLength(1);
      expect(missed[0]?.endsWith("the end")).toBe(true);
      output.show("and on");
      view.draw();
      expect(missed).toHaveLength(1);
    });

    it("says nothing when all of it was drawn, however late", () => {
      const { view, missed, output } = watched();
      for (let n = 0; n * FRAME < WAITING_LIMIT + KEPT_LIMIT / 2; n += 1) output.show(frame(n));
      view.draw();
      expect(view.text()).not.toContain("not shown");
      expect(missed).toEqual([]);
    });

    it("says so after what it was sent, when the relay left some out", () => {
      const { view, missed, output } = watched();
      output.show("the end the relay kept");
      output.missed();
      expect(missed).toEqual([]);
      view.draw();
      expect(missed).toEqual(["the end the relay kept"]);
    });

    it("says so at the end when only the relay left some out and the screen is behind", () => {
      const { view, missed, output } = watched();
      let n = 0;
      for (; n * FRAME < WAITING_LIMIT + KEPT_LIMIT / 2; n += 1) output.show(frame(n));
      output.missed();
      output.show("the end");
      view.draw();
      expect(view.text()).not.toContain("not shown");
      expect(missed).toHaveLength(1);
      expect(missed[0]?.endsWith("the end")).toBe(true);
    });

    it("says it once when both left some out", () => {
      const { view, missed, output } = watched();
      for (let n = 1; n <= 3_000; n += 1) output.show(frame(n));
      output.missed();
      output.show("the end");
      view.draw();
      expect(missed).toHaveLength(1);
      expect(missed[0]?.endsWith("the end")).toBe(true);
    });
  });
});
