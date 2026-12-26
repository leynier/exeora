import { DrizzleQueryError } from "drizzle-orm/errors";

/**
 * A query the database did not carry out: its kind, its table and the
 * database's reason. Never the values it was given, since an error ends up in
 * logs, in rows and in answers, wherever it happens to be caught.
 */
export class QueryError extends Error {
  override name = "QueryError";

  constructor(query: string, reason: string) {
    const kind = /^\W*(\w+)/.exec(query)?.[1]?.toLowerCase() ?? "query";
    const table = /\b(?:from|into|update)\s+"?(\w+)/i.exec(query)?.[1] ?? "no table";
    super(`Database ${kind} on ${table} failed: ${reason}`);
  }
}

/** The parts of a session that carry out a query; internal to Drizzle, and typed as such. */
interface Session {
  prepareQuery(...args: unknown[]): { queryWithCache(...args: unknown[]): Promise<unknown> };
}

/**
 * Has a database report a failed query as a `QueryError`. Every query of a
 * session is prepared and carried out here, whichever way it was written.
 */
export function reportingQueries<T>(database: T): T {
  const { session } = database as { session: Session };
  const prepare = session.prepareQuery.bind(session);
  session.prepareQuery = (...args) => {
    const prepared = prepare(...args);
    const carryOut = prepared.queryWithCache.bind(prepared);
    prepared.queryWithCache = async (...query) => {
      try {
        return await carryOut(...query);
      } catch (error) {
        if (!(error instanceof DrizzleQueryError)) throw error;
        throw new QueryError(error.query, reasonOf(error.cause));
      }
    };
    return prepared;
  };
  return database;
}

/** What D1 says, which names tables and columns. What it quotes, or calls a value, may be one. */
function reasonOf(cause: unknown): string {
  const said = cause instanceof Error ? cause.message : "unknown";
  return said
    .replace(/(for value )[\s\S]*$/, "$1…")
    .replace(/(['"`])[\s\S]*?(\1|$)/g, "…")
    .slice(0, 300);
}
