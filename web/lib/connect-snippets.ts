/** What a hidden password looks like. Always the same length, so it gives nothing away. */
export const HIDDEN_PASSWORD = "••••••••";

/** `text` without the password, also where a URI has it percent-encoded. */
export function maskPassword(text: string, password: string | null): string {
  if (!password) return text;
  return [encodeURIComponent(password), password].reduce(
    (masked, secret) => masked.replaceAll(secret, HIDDEN_PASSWORD),
    text,
  );
}

/** The line for a `.env` file. Quoted, because some readers stop at a `#` or a `&`. */
export function envLine(uri: string): string {
  return `DATABASE_URL="${uri}"`;
}

/** Points the CLI at this server instead of a local data folder. The key stays a placeholder. */
export function cliSetup(origin: string, projectSlug: string): string {
  return [
    `export KVIST_URL=${origin}`,
    `export KVIST_PROJECT=${projectSlug}`,
    "export KVIST_API_KEY=kvist_...",
  ].join("\n");
}

/** The CLI copies `main` unless told otherwise. */
export function branchSync(rootSlug: string): string {
  const parent = rootSlug === "main" ? "" : ` --parent ${rootSlug}`;
  return `kvistdb branch sync --env-file .env${parent}`;
}

/** `$OLD_DATABASE_URL` is the database to leave, so nobody pastes its password here. */
export function importDump(branchSlug: string): string {
  return [
    `pg_dump --no-owner --no-privileges "$OLD_DATABASE_URL" > dump.sql`,
    `kvistdb import dump.sql --branch ${branchSlug}`,
  ].join("\n");
}
