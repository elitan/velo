import { expect, test } from "bun:test";
import {
  branchSync,
  cliSetup,
  envLine,
  HIDDEN_PASSWORD,
  importDump,
  maskPassword,
} from "./connect-snippets";

test("a hidden password is gone from every snippet", () => {
  const uri = "postgresql://postgres%40main:s3cret-_@localhost:5432/postgres?sslmode=disable";
  for (const text of [uri, envLine(uri), `psql '${uri}'`, `${uri} ${uri}`]) {
    const masked = maskPassword(text, "s3cret-_");
    expect(masked).not.toContain("s3cret-_");
    expect(masked).toContain(`:${HIDDEN_PASSWORD}@localhost`);
  }
  // A URI has it percent-encoded.
  expect(maskPassword("postgresql://u:a%2Fb%24%26@h/d", "a/b$&")).toBe(
    `postgresql://u:${HIDDEN_PASSWORD}@h/d`,
  );
  expect(maskPassword("postgresql://u@h/d", null)).toBe("postgresql://u@h/d");
});

test("the .env line is quoted", () => {
  expect(envLine("postgresql://u:p@h/d?a=1&b=2")).toBe(
    'DATABASE_URL="postgresql://u:p@h/d?a=1&b=2"',
  );
});

test("CLI commands name the server, project and branch, and never a real key", () => {
  expect(cliSetup("https://kvist.example.com", "billing").split("\n")).toEqual([
    "export KVIST_URL=https://kvist.example.com",
    "export KVIST_PROJECT=billing",
    "export KVIST_API_KEY=kvist_...",
  ]);
  expect(branchSync("main")).toBe("kvistdb branch sync --env-file .env");
  expect(branchSync("prod")).toBe("kvistdb branch sync --env-file .env --parent prod");
  expect(importDump("feat-a").split("\n").at(-1)).toBe("kvistdb import dump.sql --branch feat-a");
});
