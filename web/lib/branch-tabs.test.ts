import { expect, test } from "bun:test";
import { branchTab } from "./branch-tabs";

test("old tab links open where the tab went", () => {
  expect(branchTab("history")).toBe("history");
  expect(branchTab("git-studio")).toBe("diff");
  expect(branchTab("schema-diff")).toBe("diff");
  for (const unknown of [undefined, null, "", "nope", "constructor"]) {
    expect(branchTab(unknown)).toBe("overview");
  }
});
