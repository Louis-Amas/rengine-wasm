/**
 * One place that decides how an amount is rendered.
 *
 * Every amount in the app is a BigInt of base units or an exact decimal string
 * from the API. Nothing here goes through a float: the human rendering rounds
 * half-up on the BigInt (see `roundToFrac`), and the full exact fixed-scale
 * value is always one hover away in the `title`. The header's "exact" toggle
 * flips every `<Amount>` in the tree to that exact string at once.
 */

import { createContext, useContext, type CSSProperties } from 'react';
import { formatAmountExact, formatAmountHuman, parseDecimal } from './format';

const ExactContext = createContext(false);

export const ExactProvider = ExactContext.Provider;

export function useExact(): boolean {
  return useContext(ExactContext);
}

/** A BigInt at `decimals` scale, or an exact decimal string carrying its own. */
export type AmountValue = bigint | string;

function resolve(value: AmountValue, decimals: number): { value: bigint; decimals: number } {
  if (typeof value === 'bigint') return { value, decimals };
  try {
    const d = parseDecimal(value);
    return { value: d.value, decimals: d.scale };
  } catch {
    return { value: 0n, decimals: 0 };
  }
}

type Props = {
  value: AmountValue;
  /** scale of a BigInt value; ignored for a decimal string. Defaults to 18. */
  decimals?: number;
  signed?: boolean;
  className?: string;
  style?: CSSProperties;
  /** rendered after the number and included in the tooltip, e.g. a symbol */
  suffix?: string;
};

export function Amount({ value, decimals = 18, signed, className, style, suffix }: Props) {
  const exact = useExact();
  const resolved = resolve(value, decimals);
  // a decimal string that failed to parse is shown verbatim rather than as 0
  if (typeof value === 'string' && resolved.decimals === 0 && !/^[-+]?\d*$/.test(value.trim())) {
    return (
      <span className={className} style={style} title={value}>
        {value}
      </span>
    );
  }
  const exactText = formatAmountExact(resolved.value, resolved.decimals, { signed });
  const shown = exact ? exactText : formatAmountHuman(resolved.value, resolved.decimals, { signed });
  return (
    <span className={className} style={style} title={suffix ? `${exactText} ${suffix}` : exactText}>
      {shown}
      {suffix ? ` ${suffix}` : ''}
    </span>
  );
}
