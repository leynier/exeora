import { and, eq, type SQL } from "drizzle-orm";
import { decryptSecret, encryptSecret } from "../cloud/credentials.js";
import { db, schema } from "../db/client.js";
import type { AiAuthKind, AiProviderId, AiProviderRow } from "../db/schema-ai.js";
import { renewedOnce } from "../renewal-lease.js";
import { noAnswer } from "./providers/http.js";
import { tokenExpiresAt } from "./providers/jwt.js";
import "../env.js";
import {
  type AiEnv,
  AiError,
  type AiProvider,
  type Credential,
  type GrantedTokens,
} from "./providers/types.js";

/**
 * The credential that speaks to a provider as the person, kept encrypted.
 *
 * An OAuth token expires and is renewed with its refresh token, which the
 * providers make good once. So one request renews and the others wait for it,
 * and the new pair is stored before it is used. Only the provider's refusal
 * of the refresh token that is stored ends the link. Every write is over the
 * row as it was read, the way `github/user-token.ts` does it.
 */

export type CredentialEnv = Pick<Env, "DB">;
export type CredentialKey = { credentialsKey: string };

/** Renewed this long before it expires, so a generation that starts now can finish. */
export const RENEW_MARGIN_MS = 5 * 60_000;
/** How long to wait before each new try to store what a provider granted. */
const STORE_AGAIN_MS = [100, 1_000];

/** What the dashboard is told of a link: never the secret. */
export interface LinkedProvider {
  provider: AiProviderId;
  kind: AiAuthKind;
  accountLabel: string | null;
}

export async function linkedProviders(
  env: CredentialEnv,
  key: CredentialKey,
  userId: string,
): Promise<LinkedProvider[]> {
  const rows = await db(env)
    .select({
      provider: schema.aiProviders.provider,
      kind: schema.aiProviders.authKind,
      accountLabel: schema.aiProviders.accountLabel,
      accessCiphertext: schema.aiProviders.accessCiphertext,
    })
    .from(schema.aiProviders)
    .where(eq(schema.aiProviders.userId, userId))
    .all();
  const linked: LinkedProvider[] = [];
  for (const { accessCiphertext, ...row } of rows) {
    // One that cannot be read has to be linked again, and is offered for it.
    if ((await open(key, accessCiphertext)) !== null) linked.push(row);
  }
  return linked;
}

/** Keeps what a provider granted, in place of whatever was kept before. */
export async function storeCredential(
  env: CredentialEnv,
  key: CredentialKey,
  userId: string,
  provider: AiProviderId,
  kind: AiAuthKind,
  granted: GrantedTokens,
  now: number = Date.now(),
): Promise<void> {
  const values = {
    authKind: kind,
    accountId: granted.accountId ?? null,
    accountLabel: granted.accountLabel ?? null,
    ...(await sealed(key, granted, now)),
  };
  await db(env)
    .insert(schema.aiProviders)
    .values({ id: rowId(), userId, provider, ...values })
    .onConflictDoUpdate({
      target: [schema.aiProviders.userId, schema.aiProviders.provider],
      set: values,
    })
    .run()
    .catch(unwritten);
}

/** What a person is told when it cannot be saved. */
export function unwritten(): never {
  throw new AiError("unavailable", "The account could not be saved. Try again in a few minutes.");
}

/** Forgets the link. True when there was one. */
export async function forgetCredential(
  env: CredentialEnv,
  userId: string,
  provider: AiProviderId,
): Promise<boolean> {
  const result = await db(env)
    .delete(schema.aiProviders)
    .where(and(eq(schema.aiProviders.userId, userId), eq(schema.aiProviders.provider, provider)))
    .run()
    .catch(unwritten);
  return result.meta.changes > 0;
}

/**
 * The credential a provider will accept as the person, renewed first when
 * it is about to expire. Throws `AiError("not_linked")` when there is none,
 * and `AiError("reconnect")` when the one there was is no longer any good.
 */
export async function current(
  env: CredentialEnv & AiEnv,
  key: CredentialKey,
  userId: string,
  provider: AiProvider,
  fetcher: typeof fetch,
  now: number = Date.now(),
): Promise<Credential> {
  let linked = false;
  const stored = async () => {
    const row = await read(env, userId, provider.id);
    // Gone while this request waited: the provider refused the renewal.
    if (!row && linked) throw reconnect(provider);
    if (!row) throw new AiError("not_linked", `${provider.label} is not linked to this account.`);
    linked = true;

    let expiresAt = row.accessExpiresAt?.getTime() ?? null;
    let access: string | null | undefined;
    if (row.authKind === "oauth" && expiresAt === null) {
      // Older Codex rows were stored without expires_in; their JWT still expires.
      access = await open(key, row.accessCiphertext);
      if (access !== null) expiresAt = tokenExpiresAt(access) ?? null;
    }
    if (row.authKind === "oauth" && expiresAt !== null && expiresAt - now <= RENEW_MARGIN_MS) {
      return null;
    }
    return access ? held(access, row) : opened(key, provider, row);
  };
  return (
    (await stored()) ??
    (await renewedOnce(env, userId, provider.id, {
      stored,
      renew: (leased) => renew(env, key, userId, provider, fetcher, now, leased),
      late: () => noAnswer(provider.label),
    }))
  );
}

/**
 * Trades the stored refresh token for a new pair, and stores it before it is
 * used. Only the provider's refusal of the refresh token that is stored ends
 * the link, and only while no other request can be renewing it.
 */
async function renew(
  env: CredentialEnv & AiEnv,
  key: CredentialKey,
  userId: string,
  provider: AiProvider,
  fetcher: typeof fetch,
  now: number,
  leased: SQL,
): Promise<Credential> {
  const row = await read(env, userId, provider.id);
  if (!row) throw reconnect(provider);
  const refreshToken = row.refreshCiphertext ? await open(key, row.refreshCiphertext) : null;
  if (row.refreshCiphertext && refreshToken === null) throw reconnect(provider);
  const granted = refreshToken === null ? null : await provider.refresh(fetcher, env, refreshToken);
  if (granted === null) {
    await forget(env, row, leased);
    // Still there when the person linked again while the provider was asked, or
    // when the lease ran out, and then it is not for this request to say.
    const latest = await read(env, userId, provider.id);
    if (latest?.accessCiphertext === row.accessCiphertext) throw noAnswer(provider.label);
    return opened(key, provider, latest);
  }

  const values = {
    ...(await sealed(key, granted, now)),
    // A provider that sends no new refresh token leaves the old one in force.
    ...(granted.refresh ? {} : { refreshCiphertext: row.refreshCiphertext }),
    ...(granted.accountId ? { accountId: granted.accountId } : {}),
    ...(granted.accountLabel ? { accountLabel: granted.accountLabel } : {}),
  };
  // Only over the pair that was read: the person may have linked again.
  if (await storedOver(env, userId, provider.id, row, values)) {
    return held(granted.access, { ...row, accountId: granted.accountId ?? row.accountId });
  }
  return opened(key, provider, await read(env, userId, provider.id));
}

/** False when the stored pair is another one by now. Tried again, since it is granted once. */
async function storedOver(
  env: CredentialEnv,
  userId: string,
  provider: AiProviderId,
  row: AiProviderRow,
  values: Partial<AiProviderRow> & Pick<AiProviderRow, "accessCiphertext">,
): Promise<boolean> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const written = await db(env).update(schema.aiProviders).set(values).where(same(row)).run();
      if (written.meta.changes > 0) return true;
      // An attempt that seemed to fail may have been the one that stored it.
      const latest = attempt === 0 ? undefined : await read(env, userId, provider);
      return latest?.accessCiphertext === values.accessCiphertext;
    } catch {
      const pause = STORE_AGAIN_MS[attempt];
      if (pause === undefined) return unwritten();
      await new Promise((resolve) => setTimeout(resolve, pause));
    }
  }
}

/**
 * One kept under another key is not to be had, and stays: with the right key
 * it is good again, and linking again puts another in its place.
 */
async function opened(
  key: CredentialKey,
  provider: AiProvider,
  row: AiProviderRow | undefined,
): Promise<Credential> {
  const access = row ? await open(key, row.accessCiphertext) : null;
  if (!row || access === null) throw reconnect(provider);
  return held(access, row);
}

/** Prefixed like every other id, without widening `ids.ts` for a row nothing else names. */
function rowId(): string {
  return `aip_${crypto.randomUUID().replaceAll("-", "")}`;
}

function held(access: string, row: Pick<AiProviderRow, "authKind" | "accountId">): Credential {
  return { kind: row.authKind, access, accountId: row.accountId ?? undefined };
}

function reconnect(provider: AiProvider): AiError {
  return new AiError(
    "reconnect",
    `${provider.label} no longer accepts this account's authorization. Link it again from the settings.`,
  );
}

async function read(env: CredentialEnv, userId: string, provider: AiProviderId) {
  return db(env)
    .select()
    .from(schema.aiProviders)
    .where(and(eq(schema.aiProviders.userId, userId), eq(schema.aiProviders.provider, provider)))
    .get();
}

/** The row, as long as it still holds the credential that was read. */
function same(row: Pick<AiProviderRow, "id" | "accessCiphertext">) {
  return and(
    eq(schema.aiProviders.id, row.id),
    eq(schema.aiProviders.accessCiphertext, row.accessCiphertext),
  );
}

/** Forgets the credential, as long as it is still the one that was found wanting. */
async function forget(
  env: CredentialEnv,
  row: Pick<AiProviderRow, "id" | "accessCiphertext">,
  leased?: SQL,
) {
  await db(env)
    .delete(schema.aiProviders)
    .where(and(same(row), leased))
    .run()
    .catch(unwritten);
}

async function sealed(key: CredentialKey, granted: GrantedTokens, now: number) {
  return {
    accessCiphertext: await encryptSecret(key.credentialsKey, granted.access),
    accessExpiresAt: granted.expiresAt === undefined ? null : new Date(granted.expiresAt),
    refreshCiphertext: granted.refresh
      ? await encryptSecret(key.credentialsKey, granted.refresh)
      : null,
    updatedAt: new Date(now),
  };
}

async function open(key: CredentialKey, ciphertext: string): Promise<string | null> {
  try {
    return await decryptSecret(key.credentialsKey, ciphertext);
  } catch {
    return null;
  }
}
