import assert from "node:assert/strict";
import { test } from "node:test";
import { parseTyped, shortcutCode } from "../src/keys.ts";

test("a shortcut follows the letter on the key, whatever the keyboard", () => {
  assert.equal(shortcutCode({ key: "z", code: "KeyZ" }), "KeyZ"); // US
  assert.equal(shortcutCode({ key: "z", code: "KeyY" }), "KeyZ"); // German
  assert.equal(shortcutCode({ key: "y", code: "KeyZ" }), "KeyY");
  assert.equal(shortcutCode({ key: "z", code: "KeyW" }), "KeyZ"); // French
  assert.equal(shortcutCode({ key: "m", code: "Semicolon" }), "KeyM");
  assert.equal(shortcutCode({ key: ",", code: "KeyM" }), "Comma");
  assert.equal(shortcutCode({ key: "Z", code: "KeyZ" }), "KeyZ"); // with Shift
});

test("a layout without Latin letters goes by the key's place", () => {
  assert.equal(shortcutCode({ key: "я", code: "KeyZ" }), "KeyZ");
  assert.equal(shortcutCode({ key: "Process", code: "KeyC" }), "KeyC");
  assert.equal(shortcutCode({ key: "é", code: "Digit2" }), "Digit2");
  assert.equal(shortcutCode({ key: "<", code: "Comma" }), "Comma"); // Shift+, steps ten frames
  assert.equal(shortcutCode({ key: " ", code: "Space" }), "Space");
});

test("a sign on a letter key is not that letter", () => {
  assert.equal(shortcutCode({ key: ";", code: "KeyZ" }), ""); // Dvorak
});

test("typed numbers are read the way people write them", () => {
  assert.equal(parseTyped("1.5"), 1.5);
  assert.equal(parseTyped("1,5"), 1.5);
  assert.equal(parseTyped(" 2.25s"), 2.25);
  assert.equal(parseTyped("30%"), 30);
  assert.equal(parseTyped("-4"), -4);
  assert.equal(parseTyped(".5"), 0.5);
  assert.equal(parseTyped("12."), 12);
  assert.equal(parseTyped("1:05"), 65);
  assert.equal(parseTyped("0:03,5"), 3.5);
  assert.equal(parseTyped("abc"), null);
  assert.equal(parseTyped(""), null);
});
