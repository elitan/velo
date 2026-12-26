import type { QueryResult } from "northstack";

export type SqlRequest = {
  sql: string;
  database: string | undefined;
  asOfCommit?: number;
  /** Set after the user agreed to change a protected branch. */
  confirmProtectedWrite?: boolean;
};
export type SqlOutput = { request: SqlRequest } & ({ result: QueryResult } | { error: string; isRefused: boolean });
type Session = {
  sql?: string;
  database?: string;
  output?: SqlOutput;
  /** Statements that were run, newest first. */
  history: string[];
};

// The editor's text, last result and history survive switching tabs and
// branches until the page is reloaded.
const sessions = new Map<string, Session>();
const HISTORY_LIMIT = 10;

export function sqlSession(branchId: string): Session {
  let session = sessions.get(branchId);
  if (!session) {
    session = { history: [] };
    sessions.set(branchId, session);
  }
  return session;
}

export function remember(branchId: string, sql: string) {
  const session = sqlSession(branchId);
  session.history = [sql, ...session.history.filter((old) => old !== sql)].slice(0, HISTORY_LIMIT);
}

/** Puts a query in a branch's editor, for links that lead there. What was there moves to history. */
export function draftSql(branchId: string, sql: string, database?: string) {
  const session = sqlSession(branchId);
  if (session.sql?.trim()) remember(branchId, session.sql);
  session.sql = sql;
  if (database) session.database = database;
  session.output = undefined;
}
