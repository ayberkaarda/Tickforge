import type { Metadata, Viewport } from "next";
import { Big_Shoulders, Martian_Mono } from "next/font/google";
import type { ReactNode } from "react";
import "./globals.css";

// Self-hosted at build time by next/font; no font request leaves the page at runtime.
const display = Big_Shoulders({
  subsets: ["latin"],
  axes: ["opsz"],
  variable: "--tf-face-display",
  display: "swap",
  // No metric overrides exist for this family; the Impact fallback is close enough.
  adjustFontFallback: false,
});

const mono = Martian_Mono({
  subsets: ["latin"],
  axes: ["wdth"],
  variable: "--tf-face-mono",
  display: "swap",
});

export const metadata: Metadata = {
  title: "Tickforge",
  description: "Order book and matching engine terminal",
};

export const viewport: Viewport = {
  themeColor: "#0f0e0d",
  colorScheme: "dark",
};

export default function RootLayout({ children }: { children: ReactNode }) {
  return (
    <html lang="en" className={`${display.variable} ${mono.variable}`}>
      <body>{children}</body>
    </html>
  );
}
