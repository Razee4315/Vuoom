import assert from "node:assert/strict";
import { test } from "node:test";
import { fileStem } from "../src/fileName.ts";

test("a project name becomes a file name every system takes", () => {
  assert.equal(fileStem("Product demo"), "Product demo");
  assert.equal(fileStem('a<b>c:"d"/e\\f|g?h*i'), "a-b-c-d-e-f-g-h-i");
  assert.equal(fileStem("  spaced \t out  "), "spaced - out");
  assert.equal(fileStem("...hidden"), "hidden");
  assert.equal(fileStem("ends with a dot."), "ends with a dot");
  assert.equal(fileStem("录制 12月24日"), "录制 12月24日");
  assert.equal(fileStem(""), "vuoom");
  assert.equal(fileStem("???"), "vuoom");
});

test("names Windows keeps for itself are changed", () => {
  assert.equal(fileStem("CON"), "_CON");
  assert.equal(fileStem("nul.mp4"), "_nul.mp4");
  assert.equal(fileStem("com1"), "_com1");
  assert.equal(fileStem("Console"), "Console");
});

test("a window title of any length fits in a path", () => {
  const long = fileStem(`${"Very long title of a web page ".repeat(12)}`);
  assert.ok(long.length <= 80, `${long.length} characters`);
  assert.ok(!/[ .]$/.test(long), "no space or dot at the end");
  const chinese = fileStem("录".repeat(200));
  assert.ok(new TextEncoder().encode(chinese).length <= 180);
  const emoji = fileStem("😀".repeat(100));
  assert.ok(!/[\uD800-\uDBFF]$/.test(emoji), "no emoji cut in half");
});
