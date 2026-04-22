export function fmtNum(
  v: string | number | undefined | null,
  digits = 4,
): string {
  if (v === undefined || v === null || v === "") return "–";
  const n = typeof v === "string" ? Number(v) : v;
  if (!Number.isFinite(n)) return String(v);
  if (n === 0) return "0";
  const abs = Math.abs(n);
  const d = abs >= 1000 ? 2 : abs >= 1 ? digits : digits + 2;
  return n.toLocaleString(undefined, { maximumFractionDigits: d });
}

export function fmtTime(ms: number): string {
  const d = new Date(ms);
  return d.toLocaleTimeString(undefined, { hour12: false });
}
