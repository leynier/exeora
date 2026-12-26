import { getOAuthApi } from "@cloudflare/workers-oauth-provider";

/** The most keys KV answers in one read. */
const BULK_KEYS = 100;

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
  const kv = passingOver(env.OAUTH_KV, clientId);
  await getOAuthApi(OPTIONS, { OAUTH_KV: kv }).deleteClient(clientId);
}

/**
 * A KV namespace that, asked for one key it has listed, reads that key's
 * neighbours in the listing too, in bulk, to pass over the grants of other
 * clients without a read for each.
 *
 * A bulk read only ever rules a grant out, and only when it plainly names
 * another client. Everything else is read from the namespace on its own, at
 * the moment the provider asks: this client's grants, so none is revoked on a
 * value read earlier, and whatever leaves a doubt, such as a key without a
 * value, a value that is not a grant, or a bulk read that failed.
 *
 * For one deletion only: an instance that outlived the call would answer with
 * grants that have since changed.
 */
function passingOver(kv: KVNamespace, clientId: string): KVNamespace {
  /** Listed and not read yet: each key, with the ones to read along with it. */
  const listed = new Map<string, string[]>();
  /** Grants of other clients, until the provider asks for them. */
  const others = new Map<string, unknown>();

  const list = async (options?: KVNamespaceListOptions) => {
    const result = await kv.list(options);
    const page = result.keys.map((key) => key.name);
    for (let start = 0; start < page.length; start += BULK_KEYS) {
      const together = page.slice(start, start + BULK_KEYS);
      // A key with no neighbours costs one read either way.
      if (together.length > 1) for (const name of together) listed.set(name, together);
    }
    return result;
  };

  const readTogether = async (names: string[]) => {
    for (const name of names) listed.delete(name);
    try {
      for (const [name, value] of await kv.get(names, "text")) {
        const grant = parsed(value);
        if (namesAnotherClient(grant, clientId)) others.set(name, grant);
      }
    } catch {
      // Over KV's size limit, or failed: each of these keys is read on its own.
    }
  };

  const get = async (name: string, options?: KVNamespaceGetOptions<"json">) => {
    const together = listed.get(name);
    if (together) await readTogether(together);

    const other = others.get(name);
    others.delete(name);
    return other !== undefined && options?.type === "json" ? other : kv.get(name, options);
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

function parsed(value: string | null): unknown {
  try {
    return value === null ? null : JSON.parse(value);
  } catch {
    return null;
  }
}

function namesAnotherClient(grant: unknown, clientId: string): boolean {
  const named = (grant as { clientId?: unknown } | null)?.clientId;
  return typeof named === "string" && named !== clientId;
}
