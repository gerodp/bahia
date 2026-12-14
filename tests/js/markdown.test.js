"use strict";

// Run with: node --test tests/js
const test = require("node:test");
const assert = require("node:assert/strict");
const { parse, parseInline } = require("../../assets/static/markdown.js");

test("bold, italics and code spans", () => {
  assert.deepEqual(parseInline("a **b** *c* `d`"), [
    { type: "text", text: "a " },
    { type: "strong", children: [{ type: "text", text: "b" }] },
    { type: "text", text: " " },
    { type: "em", children: [{ type: "text", text: "c" }] },
    { type: "text", text: " " },
    { type: "code", text: "d" },
  ]);
});

test("code spans keep their content literal", () => {
  assert.deepEqual(parseInline("`**not bold**`"), [{ type: "code", text: "**not bold**" }]);
});

test("snake_case words are not italics", () => {
  assert.deepEqual(parseInline("set max_parallel_runs now"), [{ type: "text", text: "set max_parallel_runs now" }]);
});

test("links keep only http and https targets", () => {
  assert.deepEqual(parseInline("[docs](https://example.test/a)"), [
    { type: "link", href: "https://example.test/a", children: [{ type: "text", text: "docs" }] },
  ]);
  assert.deepEqual(parseInline("[click](javascript:alert(1))"), [{ type: "text", text: "[click](javascript:alert(1))" }]);
});

test("bare URLs become links without trailing punctuation", () => {
  assert.deepEqual(parseInline("see https://example.test/x."), [
    { type: "text", text: "see " },
    { type: "link", href: "https://example.test/x", children: [{ type: "text", text: "https://example.test/x" }] },
    { type: "text", text: "." },
  ]);
});

test("HTML stays text", () => {
  assert.deepEqual(parseInline("<img src=x onerror=alert(1)>"), [{ type: "text", text: "<img src=x onerror=alert(1)>" }]);
});

test("headings, paragraphs and rules", () => {
  assert.deepEqual(parse("## Risks\nline one\nline two\n\n---\nnext"), [
    { type: "heading", level: 2, text: "Risks" },
    { type: "paragraph", text: "line one\nline two" },
    { type: "rule" },
    { type: "paragraph", text: "next" },
  ]);
});

test("nested and ordered lists", () => {
  assert.deepEqual(parse("- **What:** a\n  - detail\n- b\n\n1. first\n2. second"), [
    {
      type: "list",
      ordered: false,
      items: [
        { text: "**What:** a", children: [{ type: "list", ordered: false, items: [{ text: "detail", children: [] }] }] },
        { text: "b", children: [] },
      ],
    },
    { type: "list", ordered: true, items: [{ text: "first", children: [] }, { text: "second", children: [] }] },
  ]);
});

test("a wrapped list item continues on the next indented line", () => {
  assert.deepEqual(parse("- starts here\n  and goes on"), [
    { type: "list", ordered: false, items: [{ text: "starts here and goes on", children: [] }] },
  ]);
});

test("fenced code is kept as is", () => {
  assert.deepEqual(parse("```sh\nrm -rf **x**\n```\nafter"), [
    { type: "code", text: "rm -rf **x**" },
    { type: "paragraph", text: "after" },
  ]);
});

test("quotes are parsed as blocks", () => {
  assert.deepEqual(parse("> quoted **text**"), [
    { type: "quote", blocks: [{ type: "paragraph", text: "quoted **text**" }] },
  ]);
});

const { fromSlack } = require("../../assets/static/markdown.js");

test("Slack markup becomes readable text", () => {
  assert.equal(
    fromSlack("<@U0CH|gero> in <#C0CH|pilot> <!here> <https://ex.test/a|doc> <https://ex.test/b> &lt;x&gt; &amp;"),
    "@gero in #pilot @here [doc](https://ex.test/a) https://ex.test/b <x> &",
  );
});

test("tables: a header, its alignment and the rows, each cell with inline Markdown", () => {
  const text = [
    "Before the table.",
    "| ID | What | Status |",
    "|:---|:---:|---:|",
    "| SQ-1 | Sync with `menu.py:11` | **Partial** |",
    "SQ-2 | no outer pipes | Done",
    "",
    "After.",
  ].join("\n");
  assert.deepEqual(parse(text), [
    { type: "paragraph", text: "Before the table." },
    {
      type: "table",
      align: ["left", "center", "right"],
      header: ["ID", "What", "Status"],
      rows: [["SQ-1", "Sync with `menu.py:11`", "**Partial**"], ["SQ-2", "no outer pipes", "Done"]],
    },
    { type: "paragraph", text: "After." },
  ]);
});

test("a table row has as many cells as its header, and an escaped pipe stays in its cell", () => {
  const [table] = parse("| a | b |\n|---|---|\n| one |\n| x \\| y | z | extra |");
  assert.deepEqual(table.align, [null, null]);
  assert.deepEqual(table.rows, [["one", ""], ["x | y", "z"]]);
});

test("pipes without a delimiter row are just text", () => {
  assert.deepEqual(parse("a | b\nc | d"), [{ type: "paragraph", text: "a | b\nc | d" }]);
});
