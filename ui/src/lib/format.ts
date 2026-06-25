export function fmtNum(
  v: string | number | undefined | null,
  digits = 4,
): string {
  if (v === undefined || v === null || v === "") return "–";
  const n = typeof v === "number" ? v : Number(v);
  // Non-numeric input: surface a primitive string as-is (e.g. a label), but
  // never stringify an object — `String({})` is the "[object Object]" bug.
  if (!Number.isFinite(n)) return typeof v === "string" ? v : "–";
  if (n === 0) return "0";
  const abs = Math.abs(n);
  const d = abs >= 1000 ? 2 : abs >= 1 ? digits : digits + 2;
  return n.toLocaleString(undefined, { maximumFractionDigits: d });
}

export function fmtSigned(v: string | number | undefined, digits = 4): string {
  const n = typeof v === "string" ? Number(v) : (v ?? 0);
  const sign = n > 0 ? "+" : "";
  return sign + fmtNum(n, digits);
}

export function pctDiff(a: number, b: number): string {
  if (!Number.isFinite(a) || !Number.isFinite(b) || b === 0) return "–";
  const diff = ((a - b) / b) * 100;
  return `${diff >= 0 ? "+" : ""}${diff.toFixed(3)}%`;
}
