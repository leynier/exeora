import { and, eq, isNull } from "drizzle-orm";
import { accountAccess } from "../account-access.js";
import { revokeAccountGrants, revokeGrantsFor } from "../api/ops.js";
import { db, schema } from "../db/client.js";

/**
 * Makes sure an approval starts from nothing when the connection is not open.
 *
 * An open connection keeps its grants: the provider replaces the ones that the
 * new approval stands for. One that is new or was revoked has none to keep, so
 * whatever is still stored for it goes first. False when that could not be
 * finished, and then nothing may be approved.
 */
export async function dropEarlierGrants(
  env: Env,
  entry: { userId: string; clientId: string; projectId: string | null },
): Promise<boolean> {
  const { userId, clientId, projectId } = entry;
  const open = await db(env)
    .select({ id: schema.projectClients.id })
    .from(schema.projectClients)
    .where(
      and(
        eq(schema.projectClients.userId, userId),
        eq(schema.projectClients.clientId, clientId),
        eq(schema.projectClients.endpoint, projectId ? "project" : "account"),
        projectId ? eq(schema.projectClients.projectId, projectId) : undefined,
        isNull(schema.projectClients.revokedAt),
      ),
    )
    .limit(1)
    .get();
  if (open) return true;
  if (projectId) return revokeGrantsFor(env, userId, projectId, clientId);

  // Given every project of an account that has none: open without a row.
  if ((await accountAccess(env, { userId, clientId }))?.allProjects) return true;
  return revokeAccountGrants(env, userId, clientId);
}
