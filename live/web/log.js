// Handles are bound to a single invocation even when several jobs build the
// same path. Cursors always come from the server; JS character counts are not
// byte offsets, especially for multi-byte compiler diagnostics.
export function logUrl(runId, path, job, log, direction) {
  const query = new URLSearchParams({ log: path });
  const id = log?.invocationId || job;
  if (id) query.set("job", id);
  if (log && direction === "before") query.set("before", log.start);
  if (log && direction === "after") query.set("after", log.end);
  if (direction === "download") query.set("download", "1");
  return "/api/runs/" + encodeURIComponent(runId) + "?" + query;
}

const pageBytes = 256 * 1024;
export function joinPage(current, page, direction, following = false) {
  if (
    !current ||
    !page ||
    current.id !== page.id ||
    current.invocationId !== page.invocationId
  )
    return page;
  if (direction === "before" && page.end === current.start)
    return {
      ...page,
      start: page.start,
      end: current.end,
      text: page.text + current.text,
    };
  if (direction === "after" && page.start === current.end) {
    const merged = {
      ...page,
      start: current.start,
      text: current.text + page.text,
    };
    // Follow a moving page in memory. A paused reader can expand backward
    // through any number of earlier pages without losing their position.
    if (following && current.end - current.start >= pageBytes) {
      const boundary = current.boundary || {
        byte: current.end,
        character: current.text.length,
      };
      if (page.end - boundary.byte >= pageBytes) {
        merged.start = boundary.byte;
        merged.text = merged.text.slice(boundary.character);
      } else merged.boundary = boundary;
    }
    return merged;
  }
  // A rotation, replacement or non-contiguous response starts a new window.
  return page;
}

const sgr = /\x1b\[([0-9;]{0,30})m/g;
// Render plain text plus a small allowlist of SGR styles. Strip terminal
// commands, hyperlinks, C0/C1 and bidi controls only in this view. Downloads
// retain the original bytes.
function displayText(text) {
  return text
    .replace(/\r\n?/g, "\n")
    .replace(
      /(?:\x1b[\]PX^_]|[\x90\x98\x9d-\x9f])[^\x07\x1b\x9c\n]*(?:\x07|\x1b\\|\x9c)?/g,
      "",
    )
    .replace(/(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]?/g, (code) =>
      /^\x1b\[[0-9;]{0,30}m$/.test(code) ? code : "",
    )
    .replace(/\x1b(?!\[[0-9;]{0,30}m)[ -/]*[0-~]?/g, "")
    .replace(
      /[\x00-\x08\x0b-\x1a\x1c-\x1f\x7f-\x9f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
      "",
    );
}

export function logLines(text = "") {
  const cleaned = displayText(text);
  const lines = cleaned ? cleaned.replace(/\n$/, "").split("\n") : [];
  // Avoid creating a DOM element or a style object for every line in a
  // newline-heavy page. Only materialize the selected lines for display.
  if (!cleaned.includes("\x1b")) return { lines, plain: lines };
  let style = {};
  const styles = [];
  const plain = lines.map((line, i) => {
    styles[i] = style;
    return line.replace(sgr, (_, codes) => {
      style = applyStyle(style, codes);
      return "";
    });
  });
  return { lines, plain, styles };
}

function applyStyle({ color, bold }, params) {
  const codes = params.split(";").map(Number);
  for (let i = 0; i < codes.length; i++) {
    const num = codes[i];
    if (!num || num === 39) color = undefined;
    if (!num || num === 22) bold = false;
    if (num === 1) bold = true;
    if (num >= 30 && num <= 37) color = num - 30;
    if (num >= 90 && num <= 97) color = num - 90;
    if (num === 38 || num === 48) i += codes[i + 1] === 2 ? 4 : 2;
  }
  return { color, bold };
}

function render(lines, index, change) {
  const raw = lines.lines[index];
  const text = lines.plain[index];
  let style = lines.styles?.[index],
    position = 0;
  const parts = [];
  const add = (end) => {
    if (position < end)
      parts.push({ ...style, text: raw.slice(position, end) });
  };
  for (const match of raw.matchAll(sgr)) {
    // Avoid a pathological DOM when every character has a different style.
    // Only styling is discarded, the diagnostic stays intact.
    if (parts.length > 256)
      return { number: index + 1, text, parts: [{ text }], change };
    add(match.index);
    position = match.index + match[0].length;
    style = applyStyle(style || {}, match[1]);
  }
  add(raw.length);
  return { number: index + 1, text, parts, change };
}

export const diffLimit = 1000;
// Bound both dimensions before allocating the LCS matrix. A comparison
// affects only the displayed diff, never the searchable source or download.
export function logDiff(before, after) {
  const oldStart = Math.max(0, before.lines.length - diffLimit);
  const start = Math.max(0, after.lines.length - diffLimit);
  const values = new Map();
  function key(line) {
    if (!values.has(line)) values.set(line, values.size);
    return values.get(line);
  }
  const a = before.plain.slice(oldStart).map(key),
    b = after.plain.slice(start).map(key);
  const m = a.length,
    n = b.length;
  const lengths = Array.from({ length: m + 1 }, () => new Uint16Array(n + 1));
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      lengths[i][j] =
        a[i] === b[j]
          ? 1 + lengths[i + 1][j + 1]
          : Math.max(lengths[i + 1][j], lengths[i][j + 1]);
    }
  }
  const rows = [];
  let i = 0,
    j = 0;
  while (i < m || j < n) {
    if (i < m && j < n && a[i] === b[j]) {
      rows.push(render(after, start + j++));
      i++;
    } else if (j === n || (i < m && lengths[i + 1][j] >= lengths[i][j + 1])) {
      rows.push(render(before, oldStart + i++, "removed"));
    } else rows.push(render(after, start + j++, "added"));
  }
  return { rows, partial: !!(oldStart || start) };
}

export function visibleLog(source, diff, query, first, pageSize = 400) {
  const lines = diff ? diff.rows : source.plain;
  const matches = [];
  if (query) {
    for (let i = 0; i < lines.length; i++) {
      const text = diff ? lines[i].text : lines[i];
      if (text.toLowerCase().includes(query)) matches.push(i);
    }
  }
  const count = query ? matches.length : lines.length;
  const last = Math.max(0, count - pageSize);
  const start = Math.max(0, Math.min(first ?? last, last));
  const end = Math.min(count, start + pageSize);
  const rows = [];
  for (let i = start; i < end; i++) {
    const index = query ? matches[i] : i;
    rows.push(diff ? diff.rows[index] : render(source, index));
  }
  return { start, end, rows, count };
}
