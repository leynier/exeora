import { fileURLToPath } from "node:url";
import { cloudflareTest, readD1Migrations } from "@cloudflare/vitest-pool-workers";
import { defineConfig } from "vitest/config";
import { CIMD_DOCUMENTS } from "./src/oauth/cimd-fixtures.js";

/**
 * Runs these tests inside workerd, the same runtime as production, so the
 * Durable Object, its WebSocket hibernation behaviour and D1 are the real
 * implementations rather than stand-ins.
 *
 * `cloudflareTest` is a Vite plugin in @cloudflare/vitest-pool-workers 0.20;
 * the older `defineWorkersConfig` from `/config` no longer exists. In this
 * version `readD1Migrations` moved to the package root along with it.
 */

// Read in Node, handed to the tests as a binding, and applied by the setup
// file inside workerd. A test that reaches for D1 gets the real schema rather
// than a copy that drifts from `migrations/`.
//
// Resolved against this file rather than the working directory: vitest runs
// from the repository root, where `./migrations` is nothing.
const migrations = await readD1Migrations(fileURLToPath(new URL("./migrations", import.meta.url)));

/**
 * Everything the Worker fetches from the outside world during a test.
 *
 * Only the Client ID Metadata Documents are served, because they are the only
 * outbound request any test makes. Anything else fails loudly rather than
 * reaching the network, which is the point: a test that silently depended on
 * chatgpt.com being up would be worse than no test.
 *
 * @cloudflare/vitest-pool-workers 0.20 dropped the `fetchMock` export from
 * `cloudflare:test`, so this is the interception point that remains, and it
 * works with the `global_fetch_strictly_public` flag the CIMD support needs.
 */
const outboundService = (request: Request): Response => {
  const document = CIMD_DOCUMENTS[request.url];
  if (document === undefined) {
    return new Response(`the workers tests do not reach the network: ${request.url}`, {
      status: 502,
    });
  }

  return new Response(JSON.stringify(document), {
    headers: { "content-type": "application/json" },
  });
};

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: { configPath: "./wrangler.jsonc" },
      miniflare: {
        bindings: {
          TEST_MIGRATIONS: migrations,
          // Route-level MCP tests must not depend on a developer's .dev.vars secrets.
          REQUEST_STATE_SECRET: "test-only-request-state-secret-at-least-32-bytes",
          // Exeora Cloud switched on, so its routes and the relay's wake path
          // can be exercised. Neither value ever leaves workerd: the outbound
          // service above refuses every request they could be sent with.
          SPRITES_TOKEN: "test-org/1/not-a-real-secret",
          CLOUD_CREDENTIALS_KEY: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          // A release with cloud mode, whatever wrangler.jsonc announces today.
          LATEST_CLI_VERSION: "0.17.0",
        },
        outboundService,
      },
    }),
  ],
  test: {
    // Each test file loads the whole Worker again. Bundled once, these packages
    // are a few modules in it instead of some 250.
    deps: {
      optimizer: {
        ssr: {
          enabled: true,
          include: [
            "@modelcontextprotocol/server",
            "drizzle-orm",
            "drizzle-orm/d1",
            "drizzle-orm/errors",
            "drizzle-orm/sqlite-core",
            "hono",
            "hono/cookie",
            "hono/html",
            "zod",
          ],
        },
      },
    },
    name: "gateway",
    include: ["src/**/*.workers.test.ts"],
    setupFiles: ["./test-setup.ts"],
    // Several of them build a whole MCP server or a site. On a CI machine that
    // compiles the CLI beside them, one of 20 ms has taken more than 5 s.
    testTimeout: 20_000,
    // Set by the CI step that runs a file on wrangler's own workerd.
    provide: { wranglerRuntime: process.env.MINIFLARE_WORKERD_PATH !== undefined },
  },
});
