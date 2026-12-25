import assert from "node:assert/strict";
import { test } from "node:test";
import { matchScore } from "../src/search.ts";

const cut = (q: string) => matchScore("Cut at playhead", "Edit", "split trim remove", q);
const spotlight = (q: string) => matchScore("Spotlight tool", "Tools", "", q);

test("everyday words find a command, before labels that only share letters", () => {
  assert.ok(cut("split") >= 0);
  assert.ok(cut("split") < spotlight("split"));
  assert.ok(cut("cut") < cut("split"));
  assert.ok(cut("rem") >= 0);
});

test("what was typed is found in the label and its group, whatever the case", () => {
  assert.equal(cut("CUT"), 0);
  assert.ok(cut("edit cut") >= 0);
  assert.equal(cut(""), 0);
});

test("words that have nothing to do with it find nothing", () => {
  assert.equal(cut("microphone"), -1);
  assert.equal(cut("split microphone"), -1);
});
