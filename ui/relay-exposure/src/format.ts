/**
 * All token amounts are BigInt base units. Nothing here ever converts an amount
 * to a float; floats are used only for USD display values that the fixture
 * already provides as `amount_usd`.
 */

export const WAD_DECIMALS = 18;

const POW10: bigint[] = [];
export function pow10(n: number): bigint {
  if (n < 0) throw new Error(`pow10(${n})`);
  for (let i = POW10.length; i <= n; i++) POW10[i] = i === 0 ? 1n : POW10[i - 1] * 10n;
  return POW10[n];
}

/** Scale a base-unit amount with `decimals` up to 18-decimal fixed point. */
export function toWad(amount: string | bigint, decimals: number): bigint {
  const v = typeof amount === 'bigint' ? amount : BigInt(amount);
  if (decimals === WAD_DECIMALS) return v;
  if (decimals < WAD_DECIMALS) return v * pow10(WAD_DECIMALS - decimals);
  return v / pow10(decimals - WAD_DECIMALS);
}

function groupInt(s: string): string {
  return s.replace(/\B(?=(\d{3})+(?!\d))/g, ',');
}

export type FormatOptions = {
  /** max fraction digits kept (trailing zeros trimmed) */
  maxFrac?: number;
  /** pad the fraction back out to this many digits after trimming */
  minFrac?: number;
  /** always render a leading + for positive, non-zero values */
  signed?: boolean;
  /** thousands separators on the integer part */
  group?: boolean;
};

/**
 * Exact fixed-scale decimal rendering of a base-unit integer.
 * Truncates (never rounds up) past `maxFrac` and marks truncation with "…".
 */
export function formatUnits(value: bigint, decimals: number, opts: FormatOptions = {}): string {
  const { maxFrac = 6, minFrac = 0, signed = false, group = true } = opts;
  const neg = value < 0n;
  const abs = neg ? -value : value;
  const base = pow10(decimals);
  const intPart = abs / base;
  const fracPart = abs % base;

  let frac = decimals > 0 ? fracPart.toString().padStart(decimals, '0') : '';
  let truncated = false;
  if (frac.length > maxFrac) {
    const kept = frac.slice(0, maxFrac);
    truncated = /[1-9]/.test(frac.slice(maxFrac));
    frac = kept;
  }
  frac = frac.replace(/0+$/, '');
  if (minFrac > 0 && frac.length < minFrac) frac = frac.padEnd(Math.min(minFrac, decimals), '0');

  const sign = neg ? '-' : signed && value !== 0n ? '+' : '';
  const intStr = group ? groupInt(intPart.toString()) : intPart.toString();
  return `${sign}${intStr}${frac ? `.${frac}` : ''}${truncated ? '…' : ''}`;
}

/** 18-dec fixed point -> display string. */
export function formatWad(value: bigint, opts: FormatOptions = {}): string {
  return formatUnits(value, WAD_DECIMALS, opts);
}

/**
 * Adaptive precision for token amounts: small magnitudes keep more digits so
 * that dust (a few wei of ETH) does not display as plain "0".
 */
export function formatWadAuto(value: bigint, signed = false): string {
  const abs = value < 0n ? -value : value;
  let maxFrac = 6;
  if (abs !== 0n && abs < pow10(12)) maxFrac = 18;
  else if (abs < pow10(16)) maxFrac = 10;
  else if (abs < pow10(18)) maxFrac = 8;
  else if (abs > pow10(18) * 1_000_000n) maxFrac = 2;
  return formatWad(value, { maxFrac, signed });
}

/** USD is always two decimals. */
export function formatUsd(v: number | null | undefined): string {
  if (v == null || !Number.isFinite(v)) return '—';
  return `${v < 0 ? '-' : ''}$${Math.abs(v).toLocaleString('en-US', {
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  })}`;
}

export function shortId(id: string, head = 8, tail = 6): string {
  if (id.length <= head + tail + 1) return id;
  return `${id.slice(0, head)}…${id.slice(-tail)}`;
}

export function shortAddress(addr: string | null): string {
  if (!addr) return '—';
  return addr.length > 12 ? `${addr.slice(0, 6)}…${addr.slice(-4)}` : addr;
}

export function formatTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toISOString().slice(11, 23).replace('T', ' ');
}


/* ----------------------------------------------------- human amounts ----- */

/**
 * Exact parse of a signed fixed-scale decimal string ("-0.9487…", "207.415176")
 * into an integer and the number of fraction digits it carried. No floats.
 */
export function parseDecimal(s: string): { value: bigint; scale: number } {
  const t = s.trim();
  const neg = t.startsWith('-');
  const body = neg || t.startsWith('+') ? t.slice(1) : t;
  const dot = body.indexOf('.');
  const digits = dot === -1 ? body : body.slice(0, dot) + body.slice(dot + 1);
  const scale = dot === -1 ? 0 : body.length - dot - 1;
  if (!/^\d*$/.test(digits)) throw new Error(`not a decimal: ${s}`);
  const v = digits === '' ? 0n : BigInt(digits);
  return { value: neg ? -v : v, scale };
}

/**
 * Re-scale `value` from `decimals` down to `maxFrac` fraction digits,
 * **rounding half up on the magnitude** (i.e. half away from zero, so 0.005 ->
 * 0.01 and -0.005 -> -0.01). Done entirely in BigInt: the half is added as
 * `10^dropped / 2` before the integer division, never via a float.
 */
export function roundToFrac(value: bigint, decimals: number, maxFrac: number): bigint {
  if (maxFrac >= decimals) return value;
  const drop = pow10(decimals - maxFrac);
  const neg = value < 0n;
  const abs = neg ? -value : value;
  const q = (abs + drop / 2n) / drop;
  return neg ? -q : q;
}

/**
 * How many fraction digits a magnitude deserves when shown to a human:
 *   >= 1     -> exactly 2   (1,239.29 · -336.60)
 *   >= 0.01  -> up to 4     (0.1391)
 *   smaller  -> 6 significant digits counted from the first non-zero digit
 *               (0.000027 · 0.0000000012386), capped at the value's own scale,
 *               so a non-zero amount can never render as "0.00".
 */
function humanFracDigits(abs: bigint, decimals: number): number {
  if (abs === 0n || decimals === 0) return 0;
  const one = pow10(decimals);
  if (abs >= one) return Math.min(2, decimals);
  if (abs * 100n >= one) return Math.min(4, decimals);
  // count the zeros between the decimal point and the first significant digit
  let zeros = 0;
  for (let probe = one / 10n; probe > 0n && abs < probe; probe /= 10n) zeros++;
  return Math.min(decimals, zeros + 6);
}

/** Human rendering: grouped integer part, sensible fraction digits, no float. */
export function formatAmountHuman(value: bigint, decimals: number, opts: FormatOptions = {}): string {
  const abs = value < 0n ? -value : value;
  const frac = humanFracDigits(abs, decimals);
  const rounded = roundToFrac(value, decimals, frac);
  // >= 1 keeps both digits ("336.60"); below that trailing zeros are noise
  const minFrac = abs >= pow10(decimals) ? Math.min(2, decimals) : 0;
  return formatUnits(rounded, frac, { maxFrac: frac, minFrac, signed: opts.signed, group: true });
}

/** The full exact fixed-scale value, padded back out to its own scale. */
export function formatAmountExact(value: bigint, decimals: number, opts: FormatOptions = {}): string {
  return formatUnits(value, decimals, { maxFrac: decimals, minFrac: decimals, signed: opts.signed, group: true });
}
