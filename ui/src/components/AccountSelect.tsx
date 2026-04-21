"use client";

import type { AccountKey } from "@/lib/accounts";
import { accountKeyToString } from "@/lib/accounts";

export function AccountSelect({
  accounts,
  value,
  onChange,
  disabled,
  placeholder = "choose account",
  className = "",
}: {
  accounts: AccountKey[];
  value: string;
  onChange: (next: string) => void;
  disabled?: boolean;
  placeholder?: string;
  className?: string;
}) {
  return (
    <select
      className={`field ${className}`}
      value={value}
      onChange={(e) => onChange(e.target.value)}
      disabled={disabled}
    >
      <option value="">{placeholder}</option>
      {accounts.map((a) => {
        const key = accountKeyToString(a);
        return (
          <option key={key} value={key}>
            {key}
          </option>
        );
      })}
    </select>
  );
}
