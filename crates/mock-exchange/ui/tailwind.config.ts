import type { Config } from "tailwindcss";

export default {
  content: ["./src/**/*.{ts,tsx,js,jsx,mdx}"],
  theme: {
    extend: {
      colors: {
        bg: {
          base: "#0a1012",
          elevated: "#101820",
          sunk: "#070b0f",
        },
        edge: "#1a2630",
        ink: {
          high: "#eef3f6",
          muted: "#8fa0ad",
          dim: "#5a6875",
        },
        brand: {
          500: "#36d399",
          600: "#2bb987",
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
    },
  },
  plugins: [],
} satisfies Config;
