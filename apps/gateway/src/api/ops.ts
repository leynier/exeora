import { and, eq, isNull } from "drizzle-orm";
import { endAllProjects } from "../account-access.js";
import { auditDeletionStatement, deviceProjectDeletionStatement } from "../audit-deletions.js";
import { isMetadataDocumentClient, stillAuthorized } from "../clients.js";
import { db, schema } from "../db/client.js";
import { moveDefaultLocationStatements } from "../locations-default.js";
import { isCliClient, isFirstPartyUiClient } from "../oauth/clients.js";
import { deleteOAuthClient } from "../oauth/delete-client.js";
import { forgetExtensionConsent } from "../oauth/extension.js";

/**
 * Shared account and grant operations used by both the owner's API and the
 * administration panel. They live here rather than in the route file so the
 * admin router can call the same code without a circular import.
 */

export function relayName(userId: string, deviceId: string): string {
  return `${userId}:${deviceId}`;
}

/**
 * Deletes the account and everything hanging off it.
 *
 * The order is the whole design. Machines are cut off first, because a socket
 * that is still open is the only thing here that can still run a command;
 * grants next, so no token outlives the row it was issued against; then the
 * user, whose foreign keys take the devices, projects, authorizations and audit
 * history with them in one statement. Unregistering the clients comes last,
 * because whether a client is still needed is answered by the rows that step
 * has just removed.
 *
 * Not reversible and deliberately not a soft delete: an account someone asked
 * to have deleted is not a record to keep.
 */
export async function deleteAccount(env: Env, userId: string): Promise<void> {
  const database = db(env);

  // Cloud machines first, and by name: their rows go with the user below,
  // but the Sprites behind them are only found again through these seeds.
  const machines = await database
    .select({
      deviceId: schema.cloudMachines.deviceId,
      projectId: schema.cloudMachines.projectId,
      workspaceId: schema.cloudMachines.workspaceId,
      spriteName: schema.cloudMachines.spriteName,
    })
    .from(schema.cloudMachines)
    .where(eq(schema.cloudMachines.userId, userId))
    .all();
  for (const machine of machines) {
    await env.CLOUD_MACHINE.getByName(machine.deviceId).destroy({ userId, ...machine });
  }

  const devices = await database
    .select({ id: schema.devices.id })
    .from(schema.devices)
    .where(eq(schema.devices.userId, userId))
    .all();

  for (const device of devices) {
    // Sequential rather than in parallel: each one is a call into a different
    // Durable Object, and there is no deadline pressure on a deletion.
    await env.DEVICE_RELAY.getByName(relayName(userId, device.id)).revoke();
  }

  await revokeGrants(env, userId, () => true);
  await forgetExtensionConsent(env, userId);

  // Read before the delete, since afterwards there is nothing left to read.
  const authorized = await database
    .selectDistinct({ clientId: schema.projectClients.clientId })
    .from(schema.projectClients)
    .where(eq(schema.projectClients.userId, userId))
    .all();

  // Before the delete for the same reason, and one step further: the archive
  // outlives D1, so what the maintenance job needs is the id, recorded while
  // there is still a row that explains what it means.
  await env.DB.batch([
    auditDeletionStatement(env, "user", userId),
    env.DB.prepare("DELETE FROM audit_outbox WHERE user_id = ?1").bind(userId),
    env.DB.prepare("DELETE FROM users WHERE id = ?1").bind(userId),
  ]);

  for (const client of authorized) {
    await forgetOAuthClient(env, client.clientId);
  }
}

/**
 * Soft-revokes a machine and closes its live socket.
 *
 * Returns false when the machine is missing or belongs to someone else.
 */
export async function revokeDevice(env: Env, userId: string, deviceId: string): Promise<boolean> {
  const result = await db(env)
    .update(schema.devices)
    .set({ revokedAt: new Date() })
    .where(and(eq(schema.devices.id, deviceId), eq(schema.devices.userId, userId)))
    .run();

  if (result.meta.changes === 0) return false;

  await env.DEVICE_RELAY.getByName(relayName(userId, deviceId)).revoke();
  return true;
}

/**
 * Deletes a machine's row and everything hanging off it: the projects that
 * lived nowhere else, their audit history through the deletion queue, and its
 * outbox entries.
 *
 * A project that lives somewhere else as well stays, and the first statements
 * are what keep it: they move its default location off this machine, so the
 * cascade that follows finds nothing of that project to take. A project whose
 * removal was asked for is left to go, however many places it is in.
 *
 * The archive has no device column, so a machine is not something it can be
 * asked to forget. Its projects are, and they can only be enumerated while
 * the machine is still here. Returns false when there was no such device for
 * this user.
 */
export async function permanentlyDeleteDevice(
  env: Pick<Env, "DB">,
  userId: string,
  deviceId: string,
): Promise<boolean> {
  const results = await env.DB.batch([
    ...moveDefaultLocationStatements(env, userId, deviceId),
    deviceProjectDeletionStatement(env, userId, deviceId),
    env.DB.prepare(
      `DELETE FROM audit_outbox
        WHERE user_id = ?1
          AND project_id IN (SELECT id FROM projects WHERE user_id = ?1 AND device_id = ?2)`,
    ).bind(userId, deviceId),
    env.DB.prepare("DELETE FROM devices WHERE id = ?1 AND user_id = ?2").bind(deviceId, userId),
  ]);
  return (results.at(-1)?.meta.changes ?? 0) > 0;
}

/**
 * How a revocation ended. `incomplete` is a client that is blocked while some
 * of its grants are still stored, so revoking it again has work left to do.
 */
export type Revocation = "done" | "incomplete" | "not_found";

/** What a person reads when a client was revoked and its grants were not all removed. */
export const REVOKE_INCOMPLETE = {
  error: "revoke_incomplete",
  message: "The client is blocked, but its sign-in could not be fully removed. Try again",
};

/**
 * Soft-revokes a project client row and drops the grants it was carrying.
 *
 * `not_found` when the row is missing or belongs to someone else.
 */
export async function revokeClient(
  env: Env,
  userId: string,
  clientRowId: string,
): Promise<Revocation> {
  const client = await db(env)
    .select()
    .from(schema.projectClients)
    .where(and(eq(schema.projectClients.id, clientRowId), eq(schema.projectClients.userId, userId)))
    .get();

  if (!client) return "not_found";

  await db(env)
    .update(schema.projectClients)
    .set({ revokedAt: new Date() })
    .where(eq(schema.projectClients.id, client.id))
    .run();

  return (await revokeGrantsAfter(env, userId, client)) ? "done" : "incomplete";
}

/**
 * Drops whatever grants the row that was just revoked was carrying.
 *
 * The two endpoints need different answers because their grants mean different
 * things. A per-project grant names one project and does nothing else, so
 * revoking that project revokes the grant. An account grant names `/mcp`, which
 * every project on that connection shares, so taking one project away must
 * leave it alone; only the last one closes it.
 *
 * False when a project's grants could not all be removed. An account row is
 * itself the access, so revoking it is enough whatever becomes of the grant.
 */
export async function revokeGrantsAfter(
  env: Env,
  userId: string,
  client: typeof schema.projectClients.$inferSelect,
): Promise<boolean> {
  if (client.endpoint === "project") {
    return revokeGrantsFor(env, userId, client.projectId, client.clientId);
  }

  // One project taken away by hand: "all of them" is no longer what this
  // client has, and leaving it set would hand it the next project regardless.
  await endAllProjects(env, { userId, clientId: client.clientId });

  const remaining = await db(env)
    .select({ id: schema.projectClients.id })
    .from(schema.projectClients)
    .where(
      and(
        eq(schema.projectClients.userId, userId),
        eq(schema.projectClients.clientId, client.clientId),
        eq(schema.projectClients.endpoint, "account"),
        isNull(schema.projectClients.revokedAt),
      ),
    )
    .all();

  if (remaining.length > 0) return true;

  // Same ending as emptying the list from the account view: with nothing left
  // to reach, the token goes too.
  await revokeAccountGrants(env, userId, client.clientId);
  return true;
}

/** Drops the grants a client holds for the account endpoint, and only those. False when some are left. */
export async function revokeAccountGrants(
  env: Env,
  userId: string,
  clientId: string,
): Promise<boolean> {
  await endAllProjects(env, { userId, clientId });
  return revokeGrants(
    env,
    userId,
    (grant) =>
      grant.clientId === clientId &&
      Array.isArray((grant.metadata as { projectIds?: unknown } | null)?.projectIds),
  );
}

/** Drops every grant this user holds for one client on one project. False when some are left. */
export async function revokeGrantsFor(
  env: Env,
  userId: string,
  projectId: string,
  clientId: string,
): Promise<boolean> {
  return revokeGrants(
    env,
    userId,
    (grant) =>
      grant.clientId === clientId &&
      (grant.metadata as { projectId?: string } | null)?.projectId === projectId,
  );
}

/**
 * Walks the user's grants and revokes the ones a predicate picks out.
 *
 * The walk is the same whether one client on one project is being revoked or
 * the whole account is going away, and it is the part with the cursor to get
 * right, so it lives once. Only the predicate differs.
 *
 * True only when every grant it picked is known to be gone. One that cannot be
 * removed does not keep the others: the walk goes on, and what is left is
 * found again by the next one.
 */
export async function revokeGrants(
  env: Env,
  userId: string,
  matches: (grant: { clientId: string; metadata: unknown }) => boolean,
): Promise<boolean> {
  let complete = true;

  try {
    let cursor: string | undefined;

    do {
      const page = await env.OAUTH_PROVIDER.listUserGrants(userId, {
        ...(cursor ? { cursor } : {}),
      });

      for (const grant of page.items) {
        if (!matches(grant)) continue;
        try {
          await env.OAUTH_PROVIDER.revokeGrant(grant.id, userId);
        } catch {
          complete = false;
        }
      }

      cursor = page.cursor;
    } while (cursor);
  } catch {
    // The list itself could not be read to its end.
    complete = false;
  }

  return complete;
}

/**
 * Unregisters the OAuth client itself, once nothing points at it any more.
 *
 * Clients are global objects: one registration can be shared by several
 * accounts. So this refuses every case that is knowably shared — a metadata
 * document, whose id is a URL published by the client's author; Exeora's own
 * CLI, dashboard and extension; and any client another authorization still names, whoever
 * it belongs to.
 *
 * Call this only after the rows that pointed at the client are gone, since that
 * is what `stillAuthorized` reads.
 */
export async function forgetOAuthClient(env: Env, clientId: string): Promise<void> {
  try {
    if (isMetadataDocumentClient(clientId)) return;
    if (await stillAuthorized(env, clientId)) return;

    if ((await isCliClient(env, clientId)) || (await isFirstPartyUiClient(env, clientId))) return;

    await deleteOAuthClient(env, clientId);
  } catch {
    // The client is already gone from the user's account; a stale registration
    // in KV is not worth failing the deletion they asked for.
  }
}
