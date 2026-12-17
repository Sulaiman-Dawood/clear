// Word-level diff (LCS over tokens) for the "Changes" view.
import { esc } from "./dom";

type Op = { type: "same" | "add" | "del"; text: string };

function tokenize(text: string): string[] {
  return text.match(/\s+|[\p{L}\p{N}_'’-]+|[^\s\p{L}\p{N}_]/gu) ?? [];
}

export function diffWords(before: string, after: string): Op[] | null {
  const a = tokenize(before);
  const b = tokenize(after);
  const lenA = a.length;
  const lenB = b.length;

  // Trim matching prefix and suffix tokens first; for Fix/Format most text is unchanged.
  let start = 0;
  while (start < lenA && start < lenB && a[start] === b[start]) start++;
  let endA = lenA;
  let endB = lenB;
  while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
    endA--;
    endB--;
  }

  const ops: Op[] = [];
  const push = (type: Op["type"], text: string) => {
    if (!text) return;
    const last = ops[ops.length - 1];
    if (last && last.type === type) last.text += text;
    else ops.push({ type, text });
  };

  if (start > 0) push("same", a.slice(0, start).join(""));

  const n = endA - start;
  const m = endB - start;
  if (n === 0 && m > 0) {
    push("add", b.slice(start, endB).join(""));
  } else if (m === 0 && n > 0) {
    push("del", a.slice(start, endA).join(""));
  } else if (n > 0 && m > 0) {
    // Myers O((N + M) * D) diff over the changed middle slice.
    const maxD = Math.min(n + m, 1500);
    const offset = maxD;
    const v = new Int32Array(2 * maxD + 1);
    const trace: Int32Array[] = [];
    let foundD = -1;

    for (let d = 0; d <= maxD; d++) {
      trace.push(v.slice(offset - d, offset + d + 1));
      for (let k = -d; k <= d; k += 2) {
        let x =
          k === -d || (k !== d && v[offset + k - 1] < v[offset + k + 1])
            ? v[offset + k + 1]
            : v[offset + k - 1] + 1;
        let y = x - k;
        while (x < n && y < m && a[start + x] === b[start + y]) {
          x++;
          y++;
        }
        v[offset + k] = x;
        if (x === n && y === m) {
          foundD = d;
          break;
        }
      }
      if (foundD >= 0) break;
    }

    if (foundD < 0) return null; // too many edits to diff quickly

    const midOps: Op[] = [];
    let x = n;
    let y = m;
    for (let d = foundD; d > 0; d--) {
      const prevV = trace[d];
      const k = x - y;
      const prevK =
        k === -d || (k !== d && prevV[d + k - 1] < prevV[d + k + 1]) ? k + 1 : k - 1;
      const prevX = prevV[d + prevK];
      const prevY = prevX - prevK;
      while (x > prevX && y > prevY) {
        midOps.push({ type: "same", text: a[start + x - 1] });
        x--;
        y--;
      }
      if (x === prevX) {
        midOps.push({ type: "add", text: b[start + prevY] });
      } else {
        midOps.push({ type: "del", text: a[start + prevX] });
      }
      x = prevX;
      y = prevY;
    }
    while (x > 0 && y > 0) {
      midOps.push({ type: "same", text: a[start + x - 1] });
      x--;
      y--;
    }
    for (let idx = midOps.length - 1; idx >= 0; idx--) {
      push(midOps[idx].type, midOps[idx].text);
    }
  }

  if (endA < lenA) push("same", a.slice(endA).join(""));
  return ops;
}

export function renderDiff(before: string, after: string): { html: string; changes: number } | null {
  const ops = diffWords(before, after);
  if (!ops) return null;
  // A run of deletions/insertions with nothing unchanged between them is one change.
  let changes = 0;
  let inRun = false;
  const html = ops
    .map((op) => {
      if (op.type === "same") {
        inRun = false;
        return esc(op.text);
      }
      if (/^\s+$/.test(op.text)) return op.type === "add" ? esc(op.text) : "";
      if (!inRun) changes++;
      inRun = true;
      return op.type === "add" ? `<ins>${esc(op.text)}</ins>` : `<del>${esc(op.text)}</del>`;
    })
    .join("");
  return { html, changes };
}
