import type { PanelState } from "./controller.js";

/** The ids and the panel state both suites of `relay.ts` use. */

export const PANEL = "11111111-1111-4111-8111-111111111111";
export const OTHER = "22222222-2222-4222-8222-222222222222";
export const GEN = "33333333-3333-4333-8333-333333333333";
export const REQ = "55555555-5555-4555-8555-555555555555";

export const STATE: PanelState = {
  projectId: "p1",
  workspace: null,
  tab: "explorer",
  path: "src/a.ts",
  diff: null,
  openPaths: ["src/a.ts"],
  dirtyPaths: [],
  search: null,
  pendingConfirmation: null,
  lastConfirmation: null,
};
