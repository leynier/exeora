/**
 * Prints the path of the workerd that wrangler installs, which is newer than
 * the one of the test pool. For `MINIFLARE_WORKERD_PATH`.
 */
import { realpathSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";

let from = createRequire(join(import.meta.dirname, "../apps/gateway/package.json"));
for (const name of ["wrangler", "miniflare"]) {
  from = createRequire(realpathSync(from.resolve(`${name}/package.json`)));
}
console.log(from("workerd").default);
