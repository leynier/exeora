import { getOAuthApi } from "@cloudflare/workers-oauth-provider";

/** The most keys KV answers in one read. */
const BULK_KEYS = 100;

/** Keys read ahead at once. A few batches, so their values never crowd the isolate's memory. */
const AHEAD_KEYS = 5 * BULK_KEYS;

/** The options the provider insists on. No request is ever routed through this instance. */
const unrouted = { fetch: () => new Response(null, { status: 404 }) };
const OPTIONS = {
  apiRoute: "/api/",
  apiHandler: unrouted,
  defaultHandler: unrouted,
  authorizeEndpoint: "/oauth/authorize",
  tokenEndpoint: "/oauth/token",
};

/**
 * Deletes a client and every grant it holds, for whichever user.
 *
 * The provider finds those grants by listing the ones of the whole gateway and
 * reading them one at a time, which costs a round trip, and one of the
 * operations an invocation is allowed, per grant. This is still the provider's
 * own `deleteClient`, so what counts as a match, how a grant is revoked and
 * the client going last are its decisions. Only the KV under it differs.
 */
export async function deleteOAuthClient(
  env: Pick<Env, "OAUTH_KV">,
  clientId: string,
): Promise<void> {
  await getOAuthApi(OPTIONS, { OAUTH_KV: readAhead(env.OAUTH_KV) }).deleteClient(clientId);
}

/**
 * A KV namespace that, asked for one key it has listed, reads that key's
 * neighbours in the listing too, in bulk, and answers for them from there.
 *
 * It knows nothing about how the provider names its keys, and whatever a bulk
 * read cannot answer goes to the namespace as it would have: a batch over
 * KV's size limit or that failed, a value that is not JSON, another type.
 *
 * For one deletion only. Each value is handed out once, and an instance that
 * outlived the call would answer with grants that have since changed.
 */
function readAhead(kv: KVNamespace): KVNamespace {
  /** Listed and not read yet: each key, with the ones to read along with it. */
  const listed = new Map<string, string[]>();
  const values = new Map<string, string | null>();

  const list = async (options?: KVNamespaceListOptions) => {
    const result = await kv.list(options);
    const page = result.keys.map((key) => key.name);
    for (let start = 0; start < page.length; start += AHEAD_KEYS) {
      const together = page.slice(start, start + AHEAD_KEYS);
      for (const name of together) listed.set(name, together);
    }
    return result;
  };

  const readTogether = async (names: string[]) => {
    const batches: Promise<void>[] = [];
    for (let start = 0; start < names.length; start += BULK_KEYS) {
      batches.push(readBatch(names.slice(start, start + BULK_KEYS)));
    }
    await Promise.all(batches);
  };

  const readBatch = async (names: string[]) => {
    for (const name of names) listed.delete(name);
    try {
      for (const [name, value] of await kv.get(names, "text")) values.set(name, value);
    } catch {
      // Left out of `values`, so each of these keys is read on its own.
    }
  };

  const get = async (name: string, options?: KVNamespaceGetOptions<"json">) => {
    const together = listed.get(name);
    if (together) await readTogether(together);

    const value = values.get(name);
    values.delete(name);
    if (value !== undefined && options?.type === "json") {
      try {
        return value === null ? null : JSON.parse(value);
      } catch {
        // Not JSON: the namespace's own read decides how that fails.
      }
    }
    return kv.get(name, options);
  };

  return new Proxy(kv, {
    get(target, property) {
      if (property === "get") return get;
      if (property === "list") return list;
      const member = Reflect.get(target, property);
      return typeof member === "function" ? member.bind(target) : member;
    },
  });
}
