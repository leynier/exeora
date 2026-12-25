import { env } from "cloudflare:test";
import { expect, it } from "vitest";

it("looks up repositories for installation reconciliation without scanning every account", async () => {
  const plan = await env.DB.prepare(
    "EXPLAIN QUERY PLAN SELECT project_id, repo_id FROM github_repositories WHERE installation_id = ? AND lost_access_at IS NULL",
  )
    .bind(123)
    .all<{ detail: string }>();
  expect(plan.results.map((row) => row.detail).join("\n")).toContain(
    "SEARCH github_repositories USING INDEX github_repositories_installation",
  );
});
