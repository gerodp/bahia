(() => {
"use strict";

// A small Markdown renderer for agent output, which comes from untrusted
// content. It never parses HTML: every piece of text ends up in a text node,
// links keep only http(s) targets, and the only elements it creates are the
// fixed set below. Covers what summaries use: headings, paragraphs, (nested)
// lists, quotes, code, rules, tables, bold, italics, code spans and links.

const FENCE = /^\s*```/;
const HEADING = /^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$/;
const RULE = /^\s{0,3}([-*_])(\s*\1){2,}\s*$/;
const LIST = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;
const QUOTE = /^\s{0,3}>\s?(.*)$/;
// A table's delimiter row: |---|:--:|--:| (outer pipes optional, one pipe at least).
const TABLE_DELIMITER = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)+\|?\s*$|^\s*\|\s*:?-+:?\s*\|?\s*$/;

const INLINE = new RegExp(
  [
    "(`+)([^`]|[^`][\\s\\S]*?[^`])\\1(?!`)", // 1, 2: code span
    "\\[([^\\]\\n]+)\\]\\(([^\\s)]+)\\)", // 3, 4: link
    "\\*\\*(?=\\S)([\\s\\S]*?\\S)\\*\\*", // 5: bold
    "(?<!\\w)__(?=\\S)([\\s\\S]*?\\S)__(?!\\w)", // 6: bold
    "\\*(?=[^\\s*])([\\s\\S]*?[^\\s*])\\*(?!\\*)", // 7: italics
    "(?<!\\w)_(?=[^\\s_])([\\s\\S]*?[^\\s_])_(?!\\w)", // 8: italics
    "(https?:\\/\\/[^\\s<>]*[^\\s<>.,;:!?'\")\\]])", // 9: bare URL
  ].join("|"),
);

const isWebUrl = (href) => /^https?:\/\//i.test(href);
const startsBlock = (line) => FENCE.test(line) || HEADING.test(line) || RULE.test(line) || QUOTE.test(line) || LIST.test(line);
// A table starts where a line with a pipe is followed by its delimiter row.
const startsTable = (lines, i) => lines[i].includes("|") && i + 1 < lines.length && TABLE_DELIMITER.test(lines[i + 1]);

// A table row's cells: split on the pipes that are not escaped, without the outer ones.
function cells(line) {
  const parts = line.trim().replace(/^\|/, "").replace(/(?<!\\)\|$/, "").split(/(?<!\\)\|/);
  return parts.map((cell) => cell.trim().replace(/\\\|/g, "|"));
}

function parseTable(lines, start) {
  const header = cells(lines[start]);
  const align = cells(lines[start + 1]).map((cell) =>
    cell.startsWith(":") && cell.endsWith(":") ? "center" : cell.endsWith(":") ? "right" : cell.startsWith(":") ? "left" : null,
  );
  const rows = [];
  let i = start + 2;
  while (i < lines.length && lines[i].trim() && lines[i].includes("|") && !startsBlock(lines[i])) {
    const row = cells(lines[i++]).slice(0, header.length);
    rows.push([...row, ...Array(header.length - row.length).fill("")]);
  }
  return [{ type: "table", align: align.slice(0, header.length), header, rows }, i];
}

function pushText(nodes, text) {
  const last = nodes[nodes.length - 1];
  if (last && last.type === "text") last.text += text;
  else nodes.push({ type: "text", text });
}

function parseInline(text) {
  const nodes = [];
  let rest = text;
  while (rest) {
    const m = INLINE.exec(rest);
    if (!m) {
      pushText(nodes, rest);
      break;
    }
    if (m.index) pushText(nodes, rest.slice(0, m.index));
    if (m[1] !== undefined) nodes.push({ type: "code", text: m[2] });
    else if (m[3] !== undefined) {
      if (isWebUrl(m[4])) nodes.push({ type: "link", href: m[4], children: [{ type: "text", text: m[3] }] });
      else pushText(nodes, m[0]);
    } else if (m[5] !== undefined || m[6] !== undefined) nodes.push({ type: "strong", children: parseInline(m[5] ?? m[6]) });
    else if (m[7] !== undefined || m[8] !== undefined) nodes.push({ type: "em", children: parseInline(m[7] ?? m[8]) });
    else nodes.push({ type: "link", href: m[9], children: [{ type: "text", text: m[9] }] });
    rest = rest.slice(m.index + m[0].length);
  }
  return nodes;
}

function parseList(lines, start) {
  const first = LIST.exec(lines[start]);
  const root = { type: "list", ordered: /\d/.test(first[2]), items: [] };
  const stack = [{ indent: first[1].length, list: root }];
  let latest = null; // the item a wrapped line continues
  let i = start;
  while (i < lines.length) {
    const line = lines[i];
    const m = LIST.exec(line);
    if (m) {
      const indent = m[1].length;
      while (stack.length > 1 && indent < stack[stack.length - 1].indent) stack.pop();
      let top = stack[stack.length - 1];
      const parent = top.list.items[top.list.items.length - 1];
      if (indent > top.indent && parent) {
        const sub = { type: "list", ordered: /\d/.test(m[2]), items: [] };
        parent.children.push(sub);
        stack.push({ indent, list: sub });
        top = stack[stack.length - 1];
      }
      latest = { text: m[3], children: [] };
      top.list.items.push(latest);
      i++;
    } else if (latest && /^\s+\S/.test(line) && !startsBlock(line)) {
      latest.text += " " + line.trim();
      i++;
    } else {
      break;
    }
  }
  return [root, i];
}

function parse(text) {
  const lines = String(text).replace(/\r\n?/g, "\n").split("\n");
  const blocks = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    let m;
    if (!line.trim()) {
      i++;
    } else if (FENCE.test(line)) {
      const body = [];
      i++;
      while (i < lines.length && !FENCE.test(lines[i])) body.push(lines[i++]);
      i++;
      blocks.push({ type: "code", text: body.join("\n") });
    } else if ((m = HEADING.exec(line))) {
      blocks.push({ type: "heading", level: m[1].length, text: m[2] });
      i++;
    } else if (RULE.test(line)) {
      blocks.push({ type: "rule" });
      i++;
    } else if (QUOTE.test(line)) {
      const body = [];
      while (i < lines.length && (m = QUOTE.exec(lines[i]))) {
        body.push(m[1]);
        i++;
      }
      blocks.push({ type: "quote", blocks: parse(body.join("\n")) });
    } else if (LIST.test(line)) {
      const [list, next] = parseList(lines, i);
      blocks.push(list);
      i = next;
    } else if (startsTable(lines, i)) {
      const [table, next] = parseTable(lines, i);
      blocks.push(table);
      i = next;
    } else {
      const para = [];
      while (i < lines.length && lines[i].trim() && (!para.length || !(startsBlock(lines[i]) || startsTable(lines, i)))) {
        para.push(lines[i++].trim());
      }
      blocks.push({ type: "paragraph", text: para.join("\n") });
    }
  }
  return blocks;
}

// DOM ----------------------------------------------------------------------------

function appendInline(parent, nodes, doc) {
  for (const node of nodes) {
    if (node.type === "text") {
      node.text.split("\n").forEach((part, n) => {
        if (n) parent.append(doc.createElement("br"));
        parent.append(doc.createTextNode(part));
      });
    } else if (node.type === "code") {
      const code = doc.createElement("code");
      code.textContent = node.text;
      parent.append(code);
    } else if (node.type === "strong" || node.type === "em") {
      const el = doc.createElement(node.type);
      appendInline(el, node.children, doc);
      parent.append(el);
    } else if (node.type === "link" && isWebUrl(node.href)) {
      const a = doc.createElement("a");
      a.href = node.href;
      a.target = "_blank";
      a.rel = "noopener noreferrer";
      appendInline(a, node.children, doc);
      parent.append(a);
    }
  }
}

function renderBlock(block, doc) {
  let el;
  switch (block.type) {
    case "heading":
      el = doc.createElement(block.level <= 2 ? "h5" : "h6");
      appendInline(el, parseInline(block.text), doc);
      return el;
    case "paragraph":
      el = doc.createElement("p");
      appendInline(el, parseInline(block.text), doc);
      return el;
    case "rule":
      return doc.createElement("hr");
    case "code": {
      el = doc.createElement("pre");
      const code = doc.createElement("code");
      code.textContent = block.text;
      el.append(code);
      return el;
    }
    case "quote":
      el = doc.createElement("blockquote");
      for (const inner of block.blocks) el.append(renderBlock(inner, doc));
      return el;
    case "table": {
      // Wide tables scroll sideways in their own box instead of widening the page.
      el = doc.createElement("div");
      el.className = "md-table";
      const table = doc.createElement("table");
      const row = (values, tag) => {
        const tr = doc.createElement("tr");
        values.forEach((value, n) => {
          const cell = doc.createElement(tag);
          if (block.align[n]) cell.style.textAlign = block.align[n];
          appendInline(cell, parseInline(value), doc);
          tr.append(cell);
        });
        return tr;
      };
      const head = doc.createElement("thead");
      head.append(row(block.header, "th"));
      const body = doc.createElement("tbody");
      for (const values of block.rows) body.append(row(values, "td"));
      table.append(head, body);
      el.append(table);
      return el;
    }
    case "list":
      el = doc.createElement(block.ordered ? "ol" : "ul");
      for (const item of block.items) {
        const li = doc.createElement("li");
        appendInline(li, parseInline(item.text), doc);
        for (const child of item.children) li.append(renderBlock(child, doc));
        el.append(li);
      }
      return el;
    default:
      return doc.createTextNode("");
  }
}

function render(text, doc = document) {
  const fragment = doc.createDocumentFragment();
  for (const block of parse(text)) fragment.append(renderBlock(block, doc));
  return fragment;
}

// Slack's message markup as readable Markdown text: <@U1|name> -> @name, <#C1|chan> -> #chan,
// <!here> -> @here, <url|text> -> [text](url), and Slack's &lt; &gt; &amp; escapes.
function fromSlack(text) {
  return String(text)
    .replace(/<@[UW][A-Z0-9]+\|([^>]+)>/g, "@$1")
    .replace(/<@([UW][A-Z0-9]+)>/g, "@$1")
    .replace(/<#C[A-Z0-9]+\|([^>]+)>/g, "#$1")
    .replace(/<#(C[A-Z0-9]+)>/g, "#$1")
    .replace(/<!subteam\^[A-Z0-9]+\|([^>]+)>/g, "$1")
    .replace(/<!(here|channel|everyone)(?:\|[^>]*)?>/g, "@$1")
    .replace(/<(https?:\/\/[^|>]+)\|([^>]+)>/g, "[$2]($1)")
    .replace(/<(https?:\/\/[^>]+)>/g, "$1")
    .replace(/<mailto:[^|>]+\|([^>]+)>/g, "$1")
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&amp;/g, "&");
}

const Markdown = { parse, parseInline, render, fromSlack };
if (typeof module !== "undefined" && module.exports) module.exports = Markdown;
else window.Markdown = Markdown;
})();
