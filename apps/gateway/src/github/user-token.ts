import { and, eq, type SQL } from "drizzle-orm";
import { decryptSecret, encryptSecret } from "../cloud/credentials.js";
import { db, schema } from "../db/client.js";
import "../env.js";
import { renewedOnce } from "../renewal-lease.js";
import {
  expectOk,
  type GitHubConfig,
  type GitHubEnv,
  GitHubError,
  GitHubReconnectError,
  githubConfig,
  githubFetch,
  githubHeaders,
} from "./app.js";

/**
 * The token that speaks to GitHub as the person who connected.
 *
 * An installation token answers for the installation: every repository an
 * organisation gave the app, whoever is asking. What one member of that
 * organisation may see is a question only their own token can put, so it is
 * kept, encrypted, and every list, link and credential is checked with it.
 *
 * GitHub issues it for eight hours with a refresh token that is good once.
 * Renewing it replaces both, and ends the old ones at once: so one request
 * renews and the others wait for it, and both are stored before either is
 * used. Only GitHub's refusal of the refresh token that is stored takes the
 * connection away.
 */

export type UserTokenEnv = GitHubEnv & Pick<Env, "DB">;

/** What GitHub grants for a code or for a refresh token. */
export interface GrantedTokens {
  accessToken: string;
  /** Seconds the access token lives, or null for one that does not expire. */
  expiresIn: number | null;
  refreshToken: string | null;
}

export const TOKEN_ENDPOINT = "https://github.com/login/oauth/access_token";
/** Renewed this long before it expires, so a request that starts now can finish. */
const RENEW_MARGIN_MS = 5 * 60_000;
/** How long to wait before each new try to store what GitHub granted. */
const STORE_AGAIN_MS = [100, 1_000];

/** Reads a grant out of GitHub's answer, or null for an answer that refuses one. */
export function parseGrant(body: unknown): GrantedTokens | null {
  if (body === null || typeof body !== "object") return null;
  const raw = body as { access_token?: unknown; expires_in?: unknown; refresh_token?: unknown };
  if (typeof raw.access_token !== "string" || raw.access_token === "") return null;
  return {
    accessToken: raw.access_token,
    expiresIn: typeof raw.expires_in === "number" && raw.expires_in > 0 ? raw.expires_in : null,
    refreshToken:
      typeof raw.refresh_token === "string" && raw.refresh_token !== "" ? raw.refresh_token : null,
  };
}

/** The person on GitHub, as GitHub names them. */
export interface GitHubPerson {
  login: string;
  /** GitHub's id for them, which outlasts a change of login. */
  id: number | null;
}

/** Keeps what a connection was granted, in place of whatever was kept before. */
export async function storeUserTokens(
  env: Pick<Env, "DB">,
  config: Pick<GitHubConfig, "credentialsKey">,
  userId: string,
  person: GitHubPerson,
  granted: GrantedTokens,
  now: number = Date.now(),
): Promise<void> {
  const values = {
    login: person.login,
    githubUserId: person.id,
    ...(await sealed(config, granted, now)),
  };
  await db(env)
    .insert(schema.githubUserTokens)
    .values({ userId, ...values })
    .onConflictDoUpdate({ target: schema.githubUserTokens.userId, set: values })
    .run()
    .catch(unwritten);
}

/** Whether the account has a token that this gateway can read. */
export async function hasReadableToken(env: UserTokenEnv, userId: string): Promise<boolean> {
  const config = githubConfig(env);
  const row = await read(env, userId);
  return Boolean(config && row?.accessCiphertext && (await open(config, row.accessCiphertext)));
}

/** Whether the account has a token at all. Says nothing of whether GitHub still takes it. */
export async function hasUserToken(env: Pick<Env, "DB">, userId: string): Promise<boolean> {
  const row = await db(env)
    .select({ access: schema.githubUserTokens.accessCiphertext })
    .from(schema.githubUserTokens)
    .where(eq(schema.githubUserTokens.userId, userId))
    .get();
  return Boolean(row?.access);
}

/**
 * A request to GitHub as the person. One that GitHub answers with 401 did
 * nothing there, so it is sent once more with a token that is renewed for it,
 * or that another request renewed meanwhile. When the token was revoked there
 * is none to be had, and the account is told to connect again.
 */
export async function userFetch(
  env: UserTokenEnv,
  userId: string,
  url: string,
  fetcher: typeof fetch,
  /** A GET without one. A body is sent as given, with the headers named beside it. */
  init: { method?: string; body?: string; headers?: Record<string, string> } = {},
): Promise<Response> {
  const send = ({ token }: Current) =>
    githubFetch(fetcher, url, {
      ...(init.method ? { method: init.method } : {}),
      ...(init.body === undefined ? {} : { body: init.body }),
      // The caller may add content headers, but never replace the account token
      // with an arbitrary Authorization value.
      headers: { ...githubHeaders(), ...init.headers, Authorization: `Bearer ${token}` },
    });
  const held = await current(env, userId, fetcher, Date.now());
  const response = await send(held);
  if (response.status !== 401) return response;
  await response.body?.cancel().catch(() => undefined);

  const again = await send(await current(env, userId, fetcher, Date.now(), held.sealedAccess));
  if (again.status !== 401) return again;
  await again.body?.cancel().catch(() => undefined);
  throw noAnswer();
}

/** The person's token as it is handed to something that will hold it for a while. */
export interface UserToken {
  token: string;
  /** Milliseconds since the epoch, or null for a token that does not expire. */
  expiresAt: number | null;
  /** Who GitHub says the person is, or null where that was not kept. */
  login: string | null;
}

/**
 * The person's token with when it runs out and whose it is, renewed first
 * when it is about to expire. It is what `gh` in an instance acts with: as
 * the person, and for no longer than GitHub gave them.
 *
 * Throws `GitHubReconnectError` when there is none to be had.
 */
export async function currentUserToken(
  env: UserTokenEnv,
  userId: string,
  fetcher: typeof fetch,
  now: number = Date.now(),
): Promise<UserToken> {
  const { token, expiresAt, login } = await current(env, userId, fetcher, now);
  return { token, expiresAt, login: login === "" ? null : login };
}

interface Current {
  token: string;
  /** The stored form of `token`, which is how a later write knows it is still the one. */
  sealedAccess: string;
  expiresAt: number | null;
  login: string;
}

/** A token that could be opened, with what the row it came from says of it. */
function held(
  token: string,
  sealedAccess: string,
  row: { accessExpiresAt: Date | null; login: string },
): Current {
  return {
    token,
    sealedAccess,
    expiresAt: row.accessExpiresAt?.getTime() ?? null,
    login: row.login,
  };
}

/** The token to use now. `refused` is the stored form of one that GitHub did not take. */
async function current(
  env: UserTokenEnv,
  userId: string,
  fetcher: typeof fetch,
  now: number,
  refused?: string,
): Promise<Current> {
  const config = githubConfig(env);
  if (!config) throw new GitHubReconnectError();
  const stored = async () => {
    const row = await connected(env, userId);
    const expiresAt = row.accessExpiresAt?.getTime() ?? null;
    if (row.accessCiphertext === refused) return null;
    if (expiresAt !== null && expiresAt - now <= RENEW_MARGIN_MS) return null;
    return opened(config, row);
  };
  return (
    (await stored()) ??
    (await renewedOnce(env, userId, "github", {
      stored,
      renew: (leased) => renew(env, config, userId, fetcher, now, leased),
      late: noAnswer,
    }))
  );
}

/** Trades the stored refresh token for a new pair, and stores it before it is used. */
async function renew(
  env: UserTokenEnv,
  config: GitHubConfig,
  userId: string,
  fetcher: typeof fetch,
  now: number,
  leased: SQL,
): Promise<Current> {
  const row = await connected(env, userId);
  const refreshToken = row.refreshCiphertext ? await open(config, row.refreshCiphertext) : null;
  if (row.refreshCiphertext && refreshToken === null) throw new GitHubReconnectError();
  const granted = refreshToken === null ? null : await refresh(config, refreshToken, fetcher);
  if (granted === null) {
    await forget(env, userId, row, leased);
    // Still there when the person connected again while GitHub was asked, or
    // when the lease ran out, and then it is not for this request to say.
    const latest = await connected(env, userId);
    if (latest.accessCiphertext === row.accessCiphertext) throw noAnswer();
    return opened(config, latest);
  }

  const values = await sealed(config, granted, now);
  // Only over the pair that was read: the person may have connected again.
  if (await storedOver(env, userId, row, values)) {
    return held(granted.accessToken, values.accessCiphertext, { ...values, login: row.login });
  }
  return opened(config, await connected(env, userId));
}

/**
 * One kept under another key is not to be had, and stays: with the right key
 * it is good again, and connecting again puts another in its place.
 */
async function opened(config: GitHubConfig, row: Connected): Promise<Current> {
  const token = await open(config, row.accessCiphertext);
  if (token === null) throw new GitHubReconnectError();
  return held(token, row.accessCiphertext, row);
}

/** Says nothing of the connection: the next request may well be answered. */
function noAnswer(): GitHubError {
  return new GitHubError(502, "GitHub could not answer. Try again in a few minutes.");
}

/** In place of the database's error, which repeats every value it was given. */
function unwritten(): never {
  throw noAnswer();
}

/** False when the stored pair is another one by now. Tried again, since GitHub grants it once. */
async function storedOver(
  env: Pick<Env, "DB">,
  userId: string,
  row: Connected,
  values: Awaited<ReturnType<typeof sealed>>,
): Promise<boolean> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      const written = await db(env)
        .update(schema.githubUserTokens)
        .set(values)
        .where(same(userId, row))
        .run();
      if (written.meta.changes > 0) return true;
      // An attempt that seemed to fail may have been the one that stored it.
      const latest = attempt === 0 ? undefined : await read(env, userId);
      return latest?.accessCiphertext === values.accessCiphertext;
    } catch {
      const pause = STORE_AGAIN_MS[attempt];
      if (pause === undefined) return unwritten();
      await new Promise((resolve) => setTimeout(resolve, pause));
    }
  }
}

/**
 * Null when GitHub refuses the refresh token itself, which no retry will
 * change. Whatever else it says is thrown, and says nothing of the token.
 */
async function refresh(
  config: GitHubConfig,
  refreshToken: string,
  fetcher: typeof fetch,
): Promise<GrantedTokens | null> {
  const response = await githubFetch(fetcher, TOKEN_ENDPOINT, {
    method: "POST",
    headers: {
      "User-Agent": "exeora-gateway",
      Accept: "application/json",
      "Content-Type": "application/json",
    },
    body: JSON.stringify({
      client_id: config.clientId,
      client_secret: config.clientSecret,
      grant_type: "refresh_token",
      refresh_token: refreshToken,
    }),
  });
  await expectOk(response);
  // A refusal is answered 200 with an `error` in the body.
  const body = (await response.json()) as { error?: unknown };
  if (body.error === "incorrect_client_credentials") {
    // The gateway's own secret is wrong, which is nothing the person did and
    // nothing connecting again would mend.
    throw new GitHubError(
      401,
      "GitHub refused the credentials of this gateway's app. Whoever runs the gateway has to check the app's client id and secret.",
    );
  }
  if (body.error === "bad_refresh_token") return null;
  const granted = parseGrant(body);
  if (granted === null) {
    throw noAnswer();
  }
  return granted;
}

/**
 * Forgets the token of every account connected as a person who took their
 * authorization back on GitHub, and answers with those accounts. Matched on
 * GitHub's id for the person; on the login only for a row kept before the id
 * was, since a login that was given up can be somebody else's by now.
 */
export async function forgetGitHubPerson(
  env: Pick<Env, "DB">,
  person: GitHubPerson,
): Promise<string[]> {
  const rows = await db(env)
    .select({
      userId: schema.githubUserTokens.userId,
      login: schema.githubUserTokens.login,
      githubUserId: schema.githubUserTokens.githubUserId,
    })
    .from(schema.githubUserTokens)
    .all();
  const login = person.login.toLowerCase();
  const theirs = rows
    .filter((row) =>
      row.githubUserId === null
        ? login !== "" && row.login.toLowerCase() === login
        : row.githubUserId === person.id,
    )
    .map((row) => row.userId);
  for (const userId of theirs) {
    await db(env)
      .update(schema.githubUserTokens)
      .set({
        accessCiphertext: null,
        accessExpiresAt: null,
        refreshCiphertext: null,
        updatedAt: new Date(),
      })
      .where(eq(schema.githubUserTokens.userId, userId))
      .run();
  }
  return theirs;
}

async function read(env: Pick<Env, "DB">, userId: string) {
  return db(env)
    .select()
    .from(schema.githubUserTokens)
    .where(eq(schema.githubUserTokens.userId, userId))
    .get();
}

type Row = NonNullable<Awaited<ReturnType<typeof read>>>;
/** The row of an account that has a token. */
type Connected = Row & { accessCiphertext: string };

async function connected(env: Pick<Env, "DB">, userId: string): Promise<Connected> {
  const row = await read(env, userId);
  if (!row?.accessCiphertext) throw new GitHubReconnectError();
  return { ...row, accessCiphertext: row.accessCiphertext };
}

/** The account's row, as long as it still holds the pair that was read. */
function same(userId: string, row: Connected) {
  return and(
    eq(schema.githubUserTokens.userId, userId),
    eq(schema.githubUserTokens.accessCiphertext, row.accessCiphertext),
  );
}

/** Forgets the tokens, as long as they are still the ones that were found wanting. */
async function forget(
  env: Pick<Env, "DB">,
  userId: string,
  found: Connected,
  leased?: SQL,
): Promise<void> {
  await db(env)
    .update(schema.githubUserTokens)
    .set({
      accessCiphertext: null,
      accessExpiresAt: null,
      refreshCiphertext: null,
      updatedAt: new Date(),
    })
    .where(and(same(userId, found), leased))
    .run()
    .catch(unwritten);
}

async function sealed(
  config: Pick<GitHubConfig, "credentialsKey">,
  granted: GrantedTokens,
  now: number,
) {
  return {
    accessCiphertext: await encryptSecret(config.credentialsKey, granted.accessToken),
    accessExpiresAt: granted.expiresIn === null ? null : new Date(now + granted.expiresIn * 1000),
    refreshCiphertext: granted.refreshToken
      ? await encryptSecret(config.credentialsKey, granted.refreshToken)
      : null,
    updatedAt: new Date(now),
  };
}

async function open(
  config: Pick<GitHubConfig, "credentialsKey">,
  ciphertext: string,
): Promise<string | null> {
  try {
    return await decryptSecret(config.credentialsKey, ciphertext);
  } catch {
    return null;
  }
}
