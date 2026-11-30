/** A run of text, and whether it is part of a search match. */
export interface Part {
  text: string;
  hit: boolean;
}

/** Fold one code point the way the search index compares it: base letter,
 *  lowercase ("Č" → "c"). One in, one out, so positions stay aligned. */
function fold(ch: string): string {
  const base = ch.normalize("NFD")[0] ?? ch;
  return Array.from(base.toLowerCase())[0] ?? base;
}

const WORD = /[\p{L}\p{N}]/u;

/** Split `text` into parts, marking every word prefix that matches a term of
 *  `query` — the same rule the search matched by (start of a word, case and
 *  diacritics ignored), so what lights up is exactly what was found. */
export function highlight(text: string, query: string): Part[] {
  const terms = query
    .split(/\s+/)
    .map((t) => Array.from(t.replace(/"/g, "")).map(fold))
    .filter((t) => t.length > 0)
    // longest first, so "unicredit" wins over "uni" at the same spot
    .sort((a, b) => b.length - a.length);
  const chars = Array.from(text);
  if (terms.length === 0 || chars.length === 0) return [{ text, hit: false }];
  const folded = chars.map(fold);

  const parts: Part[] = [];
  let plain = "";
  let i = 0;
  while (i < chars.length) {
    const atWordStart = i === 0 || !WORD.test(chars[i - 1]);
    const term = atWordStart
      ? terms.find((t) => t.every((c, k) => folded[i + k] === c))
      : undefined;
    if (term) {
      if (plain) parts.push({ text: plain, hit: false });
      plain = "";
      parts.push({ text: chars.slice(i, i + term.length).join(""), hit: true });
      i += term.length;
    } else {
      plain += chars[i];
      i += 1;
    }
  }
  if (plain) parts.push({ text: plain, hit: false });
  return parts;
}
