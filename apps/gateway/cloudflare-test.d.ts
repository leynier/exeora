/// <reference types="@cloudflare/vitest-pool-workers/types" />

import type { D1Migration } from "@cloudflare/vitest-pool-workers";

declare module "vitest" {
  interface ProvidedContext {
    /** Whether the tests run on the workerd that wrangler installs. */
    wranglerRuntime: boolean;
  }
}

declare module "cloudflare:test" {
  interface ProvidedEnv extends Env {
    /** Supplied by vitest.config.ts and applied in test-setup.ts. */
    TEST_MIGRATIONS: D1Migration[];
  }
}
