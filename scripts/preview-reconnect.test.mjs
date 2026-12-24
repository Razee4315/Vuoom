// Run with node --test scripts/preview-reconnect.test.mjs (Node 22.18+).
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import test from "node:test";

// Load the real client without starting the Tauri bridge.
const hooks = registerHooks({
  resolve(specifier, context, next) {
    if (specifier === "./bridge") return { shortCircuit: true, url: "data:text/javascript,export const isMock=false" };
    return next(specifier, context);
  },
});
const { PreviewClient } = await import("../src/preview.ts");
hooks.deregister();

test("preview retries once promptly, then waits for a stable stream", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  t.mock.method(performance, "now", Date.now);
  globalThis.window = globalThis;
  globalThis.document = new EventTarget();
  globalThis.requestAnimationFrame = () => 1;
  globalThis.cancelAnimationFrame = () => {};
  const sockets = [];
  globalThis.WebSocket = class {
    constructor() {
      sockets.push(this);
    }
    close() {
      this.onclose?.();
    }
  };

  const client = new PreviewClient();
  client.connect(1234, "test");
  const frameData = new Uint32Array([0, 4, 1, 1, 0, 0, 0]).buffer; // 1x1 RGBA + trailer
  function drop({ frame = true, uptime = 0, wait = 1000 } = {}) {
    const count = sockets.length;
    const ws = sockets.at(-1);
    ws.onopen();
    if (frame) ws.onmessage({ data: frameData });
    t.mock.timers.tick(uptime);
    ws.close();
    if (wait > 1) t.mock.timers.tick(wait - 1);
    assert.equal(sockets.length, count);
    t.mock.timers.tick(1);
    assert.equal(sockets.length, count + 1);
  }

  drop({ wait: 1 });
  drop();
  drop();
  drop({ frame: false, uptime: 2000 });
  drop({ uptime: 1000, wait: 1 });
  const attempts = sockets.length;
  sockets.at(-1).close(); // Failed upgrade.
  t.mock.timers.tick(999);
  assert.equal(sockets.length, attempts);
  client.disconnect();
  t.mock.timers.tick(1001);
  assert.equal(sockets.length, attempts);

  // Hiding before the prompt retry runs cancels it. Resume opens just once.
  client.connect(1234, "test");
  sockets.at(-1).onopen();
  sockets.at(-1).onmessage({ data: frameData });
  sockets.at(-1).close();
  document.hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  t.mock.timers.tick(1001);
  assert.equal(sockets.length, attempts + 1);
  document.hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  t.mock.timers.tick(1001);
  assert.equal(sockets.length, attempts + 2);
  client.disconnect();
});
