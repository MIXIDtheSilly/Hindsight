import { defineConfig } from "blume";

export default defineConfig({
  title: "Hindsight Docs",
  description:
    "Hindsight counts the time you spend writing code and keeping an eye on your agent, and stops the clock when you walk away.",
  logo: { image: "/icon.png", text: "Hindsight", href: "https://hindsight.mixidthesilly.dev/" },
  content: { root: "content" },
  github: { owner: "MIXIDtheSilly", repo: "Hindsight", dir: "docs/content" },
  navigation: { sidebar: { display: "group" } },
  theme: {
    accent: { light: "#1a4be0", dark: "#5b84ff" },
    background: { light: "#ffffff", dark: "#0e0e0f" },
    radius: "md",
    mode: "system",
    fonts: { display: "geist", body: "geist", mono: "geist-mono" },
  },
  footer: {
    links: [
      { label: "Website", href: "https://hindsight.mixidthesilly.dev/" },
      { label: "Download", href: "https://github.com/MIXIDtheSilly/Hindsight/releases" },
    ],
    socials: { slack: "https://hackclub.com/slack" },
  },
  deployment: { site: "https://hindsight.mixidthesilly.dev", base: "/docs" },
  // The generated social card only takes an SVG logo; without one it draws an "H" tile.
  // og-logo.svg wraps the Byte wave PNG (public/icon.png).
  seo: { sitemap: true, robots: false, rss: { enabled: false }, og: { logo: "/og-logo.svg" } },
});
