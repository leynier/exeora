import { createExecutionContext, env } from "cloudflare:test";
import { eq } from "drizzle-orm";
import { api } from "../api/index.js";
import { DASHBOARD_SCOPES } from "../oauth/clients.js";
import { db, schema } from "./client.js";

/** A person who is there, and nothing else of theirs. */
export async function storedUser(id: string, email: string): Promise<void> {
  await db(env).delete(schema.users).where(eq(schema.users.id, id)).run();
  await db(env).insert(schema.users).values({ id, email }).run();
}

/** A POST to the API as the OAuth provider would hand it over. */
export function call(path: string, userId: string, on: Env, body: unknown) {
  const context = createExecutionContext();
  (context as { props?: unknown }).props = {
    userId,
    scopes: [...DASHBOARD_SCOPES, "executor:connect"],
  };
  return api.fetch(
    new Request(`https://exeora.dev${path}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    }),
    on,
    context,
  );
}
