/**
 * One place that turns an engine asset id into something readable.
 *
 * The engine keys everything by `<chainId>:native` or `<chainId>:0x<token>`.
 * `/fleet/status.assets` describes every tracked asset; when the service is
 * older than that field we still recover the chain from the id itself and the
 * symbol from the chain's native or from whatever the caller already knows.
 */

import { createContext, useCallback, useContext } from 'react';
import type { FleetChain } from './fleet';
import { shortAddress } from './format';

export type AssetInfo = {
  chain_id: number;
  /** the Relay chain name, e.g. "robinhood" */
  chain: string;
  symbol: string;
  decimals: number;
  currency_id: string;
  native: boolean;
};

export type AssetMap = Record<string, AssetInfo>;

type Registry = { assets: AssetMap; chains: FleetChain[] };

const AssetsContext = createContext<Registry>({ assets: {}, chains: [] });

export const AssetsProvider = AssetsContext.Provider;

export type AssetParts = {
  symbol: string | null;
  /** display name of the chain, capitalised */
  chain: string | null;
  chainId: number | null;
  /**
   * The asset's own scale. The engine's `delta` / `opening` / `latest` strings
   * are already decimal, so this is only needed for a raw base-unit amount.
   */
  decimals: number | null;
  /** the raw `<chainId>:…` id, always kept for the tooltip */
  raw: string;
};

function pretty(name: string): string {
  return name.charAt(0).toUpperCase() + name.slice(1);
}

export function useAssetParts(): (asset: string, fallbackSymbol?: string | null) => AssetParts {
  const { assets, chains } = useContext(AssetsContext);
  return useCallback(
    (asset, fallbackSymbol) => {
      const info = assets[asset];
      const sep = asset.indexOf(':');
      const chainId = info?.chain_id ?? (sep > 0 && /^\d+$/.test(asset.slice(0, sep)) ? Number(asset.slice(0, sep)) : null);
      const rest = sep > 0 ? asset.slice(sep + 1) : '';
      const chain = chains.find((c) => c.id === chainId);
      const name = chain?.display_name ?? info?.chain ?? null;
      const symbol =
        info?.symbol ?? fallbackSymbol ?? (rest === 'native' ? (chain?.native_symbol ?? null) : null);
      return {
        symbol: symbol ?? null,
        chain: name ? pretty(name) : null,
        chainId,
        decimals: info?.decimals ?? null,
        raw: asset,
      };
    },
    [assets, chains],
  );
}

/** `ETH · Robinhood (4663)`, with the raw asset id in the tooltip. */
export function AssetLabel({
  asset,
  fallbackSymbol,
  className,
}: {
  asset: string;
  fallbackSymbol?: string | null;
  className?: string;
}) {
  const parts = useAssetParts()(asset, fallbackSymbol);
  if (!parts.symbol && !parts.chain) {
    return (
      <span className={className ? `${className} num` : 'num'} title={parts.raw}>
        {parts.raw}
      </span>
    );
  }
  return (
    <span className={className} title={parts.raw}>
      {parts.symbol && <span className="asset-sym">{parts.symbol}</span>}
      {parts.symbol && parts.chain && <span className="faint"> · </span>}
      {parts.chain && (
        <span className="asset-chain">
          {parts.chain}
          {parts.chainId != null && <span className="faint"> ({parts.chainId})</span>}
        </span>
      )}
      {!parts.symbol && asset.slice(asset.indexOf(':') + 1) !== 'native' && (
        <span className="faint num"> {shortAddress(asset.slice(asset.indexOf(':') + 1))}</span>
      )}
    </span>
  );
}
