"use strict";

// Each page loads its scripts into one global scope. A top-level name declared in two of them
// (with let, const or class) stops the page from loading, and only a browser would show it.
// Run with: node --test tests/js
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const STATIC = path.join(__dirname, "../../assets/static");

// The page's own scripts, in the order it loads them. The vendored xterm is left out: it is third-party.
function pageScripts(page) {
  const html = fs.readFileSync(path.join(STATIC, page), "utf8");
  return [...html.matchAll(/<script src="\/static\/([^"]+)"><\/script>/g)]
    .map((match) => match[1])
    .filter((name) => !name.startsWith("vendor/"));
}

// Runs each script in one shared context, as a browser would. Without a document the scripts stop
// at their first use of the page, which is fine; a name declared twice fails before any of it runs.
function redeclarations(sources) {
  const global = {};
  global.window = global; // as in a browser: window.Projects is a global
  const context = vm.createContext(global);
  const found = [];
  for (const [name, source] of sources) {
    try {
      vm.runInContext(source, context, { filename: name });
    } catch (error) {
      if (error.name === "SyntaxError") found.push(`${name}: ${error.message}`);
    }
  }
  return found;
}

test("a name declared at the top of two scripts is caught", () => {
  const found = redeclarations([["a.js", "const shared = 1;"], ["b.js", "let shared = 2;"]]);
  assert.equal(found.length, 1);
  assert.match(found[0], /b\.js: .*shared/);
});

for (const page of fs.readdirSync(STATIC).filter((name) => name.endsWith(".html"))) {
  const scripts = pageScripts(page);
  if (scripts.length === 0) continue;
  test(`${page} loads ${scripts.join(", ")} without a name declared twice`, () => {
    const sources = scripts.map((name) => [name, fs.readFileSync(path.join(STATIC, name), "utf8")]);
    assert.deepEqual(redeclarations(sources), []);
  });
}
