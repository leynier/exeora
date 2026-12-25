import { env } from "cloudflare:test";
import { getOAuthApi } from "@cloudflare/workers-oauth-provider";

/**
 * The provider's own code over real KV contents, for tests about what happens
 * when the storage of the grants fails.
 *
 * Not a `.test.ts` file, so vitest does not collect it as a suite of its own.
 */

const unrouted = { fetch: () => new Response(null, { status: 404 }) };
const OPTIONS = {
  apiRoute: "/api/",
  apiHandler: unrouted,
  defaultHandler: unrouted,
  authorizeEndpoint: "/oauth/authorize",
  tokenEndpoint: "/oauth/token",
};

type Operation = "get" | "list" | "delete";

/** The real provider, over a namespace that fails while `fails` says so. */
export function grantStorage() {
  const state = { fails: (_operation: Operation, _key: string) => false };
  const OAUTH_KV = new Proxy(env.OAUTH_KV, {
    get(target, property) {
      const member = Reflect.get(target, property);
      if (typeof member !== "function") return member;
      if (property !== "get" && property !== "list" && property !== "delete") {
        return member.bind(target);
      }
      return async (first: unknown, ...rest: unknown[]) => {
        const key =
          typeof first === "string" ? first : String((first as { prefix?: string })?.prefix);
        if (state.fails(property, key)) throw new Error("storage unavailable");
        return member.call(target, first, ...rest);
      };
    },
  });
  const bindings = {
    OAUTH_KV,
    OAUTH_PROVIDER: getOAuthApi(OPTIONS as never, { OAUTH_KV } as never),
  };
  return { state, bindings };
}

/** Stores a grant with one token. */
export async function storeGrant(
  userId: string,
  id: string,
  clientId: string,
  metadata: { projectId: string | null; projectIds?: string[] },
) {
  await env.OAUTH_KV.put(
    `grant:${userId}:${id}`,
    JSON.stringify({ id, clientId, userId, scope: [], metadata }),
  );
  await env.OAUTH_KV.put(`token:${userId}:${id}:t`, "{}");
}

/** What is stored for the account, by the name of its grant. */
export async function storedFor(userId: string) {
  const names = async (kind: string) =>
    (await env.OAUTH_KV.list({ prefix: `${kind}:${userId}:` })).keys.map(
      (key) => key.name.split(":")[2] ?? "",
    );
  return { grants: await names("grant"), tokens: await names("token") };
}

/** Empties KV, but for the ids of Exeora's own clients. */
export async function resetStorage() {
  for (const { name } of (await env.OAUTH_KV.list()).keys) await env.OAUTH_KV.delete(name);
  await env.OAUTH_KV.put("cli_client_id", "first_party_cli");
  await env.OAUTH_KV.put("dashboard_client_id", "first_party_dashboard");
}
