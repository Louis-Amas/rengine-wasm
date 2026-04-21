"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";
import clsx from "clsx";

const LINKS = [
  { href: "/", label: "dashboard" },
  { href: "/trades", label: "trades" },
  { href: "/exposures", label: "exposures" },
  { href: "/markets", label: "markets" },
  { href: "/components", label: "components" },
] as const;

export function PageNav() {
  const pathname = usePathname();
  return (
    <nav className="mb-4 flex flex-wrap items-center gap-2 text-xs">
      {LINKS.map((link) => {
        const active =
          link.href === "/"
            ? pathname === "/"
            : pathname?.startsWith(link.href);
        return (
          <Link
            key={link.href}
            href={link.href}
            className={clsx(
              "rounded-md border px-3 py-1.5 transition-colors",
              active
                ? "border-brand-500 bg-brand-500/10 text-brand-500"
                : "border-edge bg-bg-elevated text-ink-muted hover:border-brand-500 hover:text-ink-high",
            )}
          >
            {link.label}
          </Link>
        );
      })}
    </nav>
  );
}
