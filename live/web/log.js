// Use only numeric SGR colors, never markup or terminal links. Limit the
// number of rendered lines and the diff matrix even for newline-heavy output.
export function logLines(text = "") {
  const lines = text.replace(/\n$/, "").split("\n");
  const skipped = Math.max(0, lines.length - 1000);
  let color, bold;
  const rows = lines.slice(skipped).map((line, n) => {
    const parts = [];
    let position = 0;
    const add = (end) => {
      if (position < end)
        parts.push({ color, bold, text: line.slice(position, end) });
    };
    for (const code of line.matchAll(/\x1b\[([0-9;]{0,20})m/g)) {
      add(code.index);
      position = code.index + code[0].length;
      for (const num of code[1].split(";").map(Number)) {
        if (!num || num === 39) color = undefined;
        if (!num || num === 22) bold = false;
        if (num === 1) bold = true;
        if (num >= 30 && num <= 37) color = num - 30;
        if (num >= 90 && num <= 97) color = num - 90;
      }
    }
    add(line.length);
    return {
      number: n + skipped + 1,
      text: parts.map((p) => p.text).join(""),
      parts,
    };
  });
  return { rows: text ? rows : [], skipped };
}

// A unified diff on visible text ignores terminal styling and accounts for
// repeated lines, which are common in configure and compiler output.
export function logDiff(before, after) {
  const m = before.length,
    n = after.length;
  const lengths = Array.from({ length: m + 1 }, () => new Uint16Array(n + 1));
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      lengths[i][j] =
        before[i].text === after[j].text
          ? 1 + lengths[i + 1][j + 1]
          : Math.max(lengths[i + 1][j], lengths[i][j + 1]);
    }
  }
  const result = [];
  let i = 0,
    j = 0;
  while (i < m || j < n) {
    if (i < m && j < n && before[i].text === after[j].text) {
      result.push(after[j++]);
      i++;
    } else if (j === n || (i < m && lengths[i + 1][j] >= lengths[i][j + 1])) {
      result.push({ ...before[i++], change: "removed" });
    } else result.push({ ...after[j++], change: "added" });
  }
  return result;
}
