import type { Metadata } from "next";
import "./globals.css";

export const metadata: Metadata = {
  title: "rengine · control",
  description: "Live trading state and control plane for the rengine engine.",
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
