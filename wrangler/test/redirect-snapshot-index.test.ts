import { test } from "node:test";
import assert from "node:assert/strict";
import { RedirectStore } from "../src/redirect-store.ts";

test("snapshot index keeps the first row for duplicate slugs", async () => {
  const store = new RedirectStore(undefined, undefined, [
    { slug: "reddit", inviteCode: "firstCode" },
    { slug: "reddit", inviteCode: "secondCode" },
  ]);
  assert.equal((await store.lookup("reddit"))?.inviteCode, "firstCode");
});
