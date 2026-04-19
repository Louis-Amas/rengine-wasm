import type { Metadata } from "next";
import "./globals.css";

export const metadata: Metadata = {
  title: "mock-exchange · control",
  description:
    "Inspect and drive the in-process mock exchange used by rengine integration tests.",
};

export default function RootLayout({
  children,
}: {
  children: React.ReactNode;
}) {
  return (
    <html lang="en">
      <body>
        <div className="mx-auto max-w-[1400px] px-6 py-6">{children}</div>
      </body>
    </html>
  );
}
