import assert from "node:assert/strict";
import { test } from "node:test";
import { keepWithin, lockedRect } from "../src/geometry.ts";

const near = (a: number, b: number, what: string) => assert.ok(Math.abs(a - b) < 1e-9, `${what}: ${a} is not ${b}`);

test("a locked region keeps its shape wherever it is dragged", () => {
  for (const [vw, vh] of [
    [1920, 1080],
    [2560, 1080],
    [1080, 1920],
  ]) {
    for (const ratio of [16 / 9, 9 / 16, 1, 4 / 5]) {
      for (const hx of [-1, 0, 1]) {
        for (const hy of [-1, 0, 1]) {
          if (hx === 0 && hy === 0) continue;
          for (const width of [64, 400, 5000]) {
            const r = lockedRect(vw * 0.3, vh * 0.4, hx, hy, width, ratio, vw, vh);
            near(r.w / r.h, ratio, `shape at ${hx},${hy}`);
            assert.ok(r.x >= -1e-9 && r.y >= -1e-9, "starts on the screen");
            assert.ok(r.x + r.w <= vw + 1e-6 && r.y + r.h <= vh + 1e-6, "ends on the screen");
          }
        }
      }
    }
  }
});

test("a corner handle leaves the opposite corner where it is", () => {
  const r = lockedRect(100, 100, 1, 1, 300, 1, 1920, 1080);
  assert.deepEqual(r, { x: 100, y: 100, w: 300, h: 300 });
  const l = lockedRect(800, 700, -1, -1, 300, 1, 1920, 1080);
  assert.deepEqual(l, { x: 500, y: 400, w: 300, h: 300 });
});

test("a move stops at the edge without squeezing anything", () => {
  near(keepWithin(0.5, 0.2, 0.7), 0.3, "right edge");
  near(keepWithin(-0.5, 0.2, 0.7), -0.2, "left edge");
  near(keepWithin(0.1, 0.2, 0.7), 0.1, "in between");
});
