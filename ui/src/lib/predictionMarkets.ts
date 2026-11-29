export interface MarketMetadata {
  venue: string;
  instrument: string;
  market_type: "spot" | "perp" | "prediction" | string;
  quote_volume_24h: number | string | null;
  open_interest: number | string | null;
  expiry: string | null;
  resolution_source: string | null;
  extra_json: string;
  updated_at: string;
}

export interface OutcomeInfo {
  instrument: string;
  question: string | null;
  outcomeLabel: string | null;
  side: "yes" | "no" | "other" | null;
  conditionId: string | null;
  quoteVolume24h: number | null;
}

export interface MarketGroup {


  key: string;
  question: string;
  outcomes: OutcomeInfo[];


  topVolume: number;
}

function toNumber(v: unknown): number | null {
  if (v == null) return null;
  const n = typeof v === "string" ? Number(v) : typeof v === "number" ? v : NaN;
  return Number.isFinite(n) ? n : null;
}


export function outcomeFromMetadata(row: MarketMetadata): OutcomeInfo | null {
  if (row.market_type !== "prediction") return null;
  let extra: Record<string, unknown> = {};
  try {
    extra = JSON.parse(row.extra_json || "{}");
  } catch {
    extra = {};
  }
  const question =
    typeof extra.question === "string" ? (extra.question as string) : null;
  const outcomeLabel =
    typeof extra.outcome_label === "string"
      ? (extra.outcome_label as string)
      : null;
  const sideRaw =
    typeof extra.side === "string" ? (extra.side as string).toLowerCase() : null;
  const side =
    sideRaw === "yes" || sideRaw === "no" || sideRaw === "other"
      ? (sideRaw as "yes" | "no" | "other")
      : null;
  const conditionId =
    typeof extra.condition_id === "string" ? (extra.condition_id as string) : null;

  return {
    instrument: row.instrument,
    question,
    outcomeLabel,
    side,
    conditionId,
    quoteVolume24h: toNumber(row.quote_volume_24h),
  };
}


export function groupOutcomes(outcomes: OutcomeInfo[]): MarketGroup[] {
  const groups = new Map<string, OutcomeInfo[]>();
  for (const o of outcomes) {
    const key = o.conditionId ?? o.instrument;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key)!.push(o);
  }

  const sideRank = (s: OutcomeInfo["side"]) =>
    s === "yes" ? 0 : s === "no" ? 1 : 2;

  const result: MarketGroup[] = [];
  for (const [key, list] of groups) {
    list.sort((a, b) => {
      const d = sideRank(a.side) - sideRank(b.side);
      if (d !== 0) return d;
      return (a.outcomeLabel ?? "").localeCompare(b.outcomeLabel ?? "");
    });
    const question =
      list.find((o) => o.question)?.question ?? list[0]?.instrument ?? key;
    const topVolume = list.reduce(
      (max, o) => Math.max(max, o.quoteVolume24h ?? 0),
      0,
    );
    result.push({ key, question, outcomes: list, topVolume });
  }

  result.sort((a, b) => {
    if (b.topVolume !== a.topVolume) return b.topVolume - a.topVolume;
    return a.question.localeCompare(b.question);
  });
  return result;
}

export function outcomeDisplayLabel(o: OutcomeInfo): string {
  if (o.side === "yes") return "YES";
  if (o.side === "no") return "NO";
  if (o.outcomeLabel) return o.outcomeLabel;
  return o.instrument;
}
