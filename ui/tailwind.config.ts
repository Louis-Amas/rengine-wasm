import type { Config } from "tailwindcss";

export default {
  content: ["./src/**/*.{ts,tsx,js,jsx,mdx}"],
  theme: {
    extend: {
      colors: {
        bg: {
          base: "#0b0f19",
          elevated: "#111826",
          sunk: "#070a12",
        },
        edge: "#1f2a3c",
        ink: {
          high: "#f5f7fa",
          muted: "#9aa7bd",
          dim: "#5c6b84",
        },
        brand: {
          500: "#7c5cff",
          600: "#6a49f0",
        },
        bull: "#2bd4a0",
        bear: "#ff5d7a",
        warn: "#f5b34a",
      },
      fontFamily: {
        mono: ["'JetBrains Mono'", "ui-monospace", "SFMono-Regular", "Menlo", "monospace"],
        sans: ["Inter", "system-ui", "sans-serif"],
      },
      boxShadow: {
        card: "0 1px 0 rgba(255,255,255,0.04) inset, 0 20px 50px -30px rgba(0,0,0,0.6)",
      },
      animation: {
        "pulse-soft": "pulseSoft 2.4s ease-in-out infinite",
      },
      keyframes: {
        pulseSoft: {
          "0%,100%": { opacity: "1" },
          "50%": { opacity: "0.55" },
        },
      },
    },
  },
  plugins: [],
} satisfies Config;
