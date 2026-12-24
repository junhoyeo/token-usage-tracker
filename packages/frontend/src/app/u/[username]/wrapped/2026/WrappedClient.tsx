"use client";

import Link from "next/link";
import { useState, useSyncExternalStore } from "react";
import { toast } from "react-toastify";
import styled from "styled-components";
import { Navigation } from "@/components/layout/Navigation";
import { cardSizes, wrappedPath, type CardFormat, type CardTheme } from "@/lib/wrapped/card";
import { getRarity } from "@/lib/wrapped/rarity";
import type { WrappedStats } from "@/lib/wrapped/stats";

interface WrappedProps {
  stats: Omit<WrappedStats, "counts">;
  character: { name: string; line: string };
  shareUrl: string;
}

const mobile = "(max-width: 639px)";

function subscribe(listener: () => void) {
  const query = window.matchMedia(mobile);
  query.addEventListener("change", listener);
  return () => query.removeEventListener("change", listener);
}

export default function WrappedClient({ stats, character, shareUrl }: WrappedProps) {
  const small = useSyncExternalStore(subscribe, () => window.matchMedia(mobile).matches, () => false);
  const [choice, setChoice] = useState<CardFormat>();
  const [theme, setTheme] = useState<CardTheme>("dark");
  const [failed, setFailed] = useState<string | null>(null);
  const [manualCopy, setManualCopy] = useState(false);
  const format = choice ?? (small ? "story" : "wide");
  const profile = `/u/${encodeURIComponent(stats.username)}`;
  const card = (size: CardFormat) => `${wrappedPath(stats.username)}/card?format=${size}&theme=${theme}`;
  const src = card(format);

  async function copyLink() {
    try {
      await navigator.clipboard.writeText(shareUrl);
      setManualCopy(false);
      toast.success("Wrapped link copied.");
    } catch {
      setManualCopy(true);
      toast.error("Couldn’t copy the link. Select the URL to copy it manually.");
    }
  }

  const rarity = getRarity(stats);
  const rank = stats.rank === null ? "Unranked" : `#${stats.rank.toLocaleString("en-US")}`;
  const standing = rarity && stats.rankedUsers !== null
    ? `${rank} of ${stats.rankedUsers.toLocaleString("en-US")}`
    : rank;
  const tier = rarity?.topPercent != null ? `${rarity.name} (top ${rarity.topPercent}%)` : rarity?.name;
  const identity = [
    ["Character", character.name],
    ["Rank", standing],
    ...(tier ? [["Rarity", tier]] : []),
    ...(rarity?.mythic ? [["Distinction", "Mythic (top 3)"]] : []),
  ];
  const description = identity.map(([label, value]) => `${label}: ${value}.`).join(" ");
  const facts = [
    ...identity,
    ["Tokens", stats.tokens.toLocaleString("en-US")],
    ["Estimated cost", stats.cost.toLocaleString("en-US", { style: "currency", currency: "USD" })],
    ["Active days", stats.activeDays],
    ["Longest streak", `${stats.longestStreak} ${stats.longestStreak === 1 ? "day" : "days"}`],
    ["Biggest day", `${stats.biggestDay.toLocaleString("en-US")} tokens`],
    ["Visible agents", stats.agentCount],
  ] as const;

  return (
    <div className="service-page-shell">
      <Navigation />
      <Main className="service-main" id="main-content">
        <header>
          <Link href={profile} prefetch={false}>← @{stats.username}</Link>
          <h1>Wrapped 2026</h1>
        </header>
        <Toolbar>
          <div role="group" aria-label="Card format">
            {(["wide", "story"] as const).map((size) => (
              <button key={size} type="button" aria-pressed={format === size} onClick={() => setChoice(size)}>
                {size === "wide" ? "Wide" : "Story"}
              </button>
            ))}
          </div>
          <div role="group" aria-label="Card theme">
            {(["dark", "light"] as const).map((mode) => (
              <button key={mode} type="button" aria-pressed={theme === mode} onClick={() => setTheme(mode)}>
                {mode === "dark" ? "Dark" : "Light"}
              </button>
            ))}
          </div>
        </Toolbar>
        {failed === src ? (
          <ErrorMessage role="alert">
            Couldn’t load the card.
            <button type="button" onClick={() => setFailed(null)}>Try again</button>
          </ErrorMessage>
        ) : (
          <Preview>
            {/* Select the mobile image before hydration without requesting both JPEGs. */}
            {!choice && <source media={mobile} srcSet={card("story")} {...cardSizes.story} />}
            {/* eslint-disable-next-line @next/next/no-img-element */}
            <img
              src={src}
              {...cardSizes[format]}
              alt={`@${stats.username}’s Wrapped 2026. ${description} ${character.line}`}
              onError={() => setFailed(src)}
            />
          </Preview>
        )}
        <Actions>
          {failed !== src && (
            <a href={src} download={`tokscale-${stats.username}-wrapped-2026-${format}-${theme}.jpg`}>
              Download JPEG
            </a>
          )}
          <button type="button" onClick={copyLink}>Copy link</button>
        </Actions>
        {manualCopy && (
          <input aria-label="Wrapped page URL" readOnly value={shareUrl} onFocus={(event) => event.target.select()} />
        )}
        <Meta>
          <details open={failed === src || undefined}>
            <summary>2026 stats</summary>
            <dl>
              {facts.map(([label, value]) => (
                <div key={label}><dt>{label}</dt><dd>{value}</dd></div>
              ))}
            </dl>
          </details>
          <a href="https://github.com/HulkInTherapy/slopie">Design by Slopie</a>
        </Meta>
      </Main>
    </div>
  );
}

const Main = styled.main`
  &.service-main {
    max-width: 1024px;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  h1 {
    font-size: clamp(20px, 3vw, 24px);
    font-weight: 600;
    white-space: nowrap;
  }

  header a {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }

  a, summary {
    color: var(--service-text-muted);
    font-size: 14px;
    cursor: pointer;
    &:hover { color: var(--service-text); }
  }

  button, input {
    font: inherit;
    font-size: 14px;
    background: transparent;
    color: inherit;
    border: 1px solid var(--service-border-strong);
    border-radius: 8px;
    padding: 0 12px;
    min-height: 36px;
  }

  button {
    cursor: pointer;
    &:hover { background: var(--service-surface-muted); }
  }

  :focus-visible {
    outline: 2px solid var(--service-focus);
    outline-offset: 2px;
  }

  @media (pointer: coarse) {
    button, a, summary { min-height: 44px; }
    header a, summary { line-height: 44px; }
  }
`;

const Toolbar = styled.div`
  display: flex;
  justify-content: center;
  gap: 12px;

  div {
    display: flex;
    border: 1px solid var(--service-border-strong);
    border-radius: 8px;
  }

  button {
    border: 0;
    border-radius: 7px;
    color: var(--service-text-muted);
    padding: 0 clamp(8px, 3vw, 16px);
    &[aria-pressed="true"] {
      background: var(--service-accent-soft);
      color: var(--service-focus);
      font-weight: 600;
    }
  }
`;

const Preview = styled.picture`
  display: block;

  img {
    display: block;
    width: 100%;
    height: auto;
    margin: auto;
    border-radius: 12px;
    background: var(--service-surface);
  }

  img[width="1080"] { max-width: clamp(280px, 37svh, 432px); }
  @media ${mobile} {
    source + img { max-width: clamp(280px, 37svh, 432px); }
  }
`;

const Actions = styled.div`
  display: flex;
  justify-content: center;
  gap: 8px;

  a {
    display: inline-flex;
    align-items: center;
    border-radius: 8px;
    padding: 0 16px;
    font-weight: 600;
    background: var(--service-accent);
    color: var(--service-accent-foreground);
    &:hover {
      background: var(--service-accent-hover);
      color: var(--service-accent-foreground);
    }
  }
`;

const ErrorMessage = styled.div`
  display: grid;
  justify-items: center;
  gap: 12px;
  padding: 64px 0;
`;

const Meta = styled.div`
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 12px;
  border-top: 1px solid var(--service-border);
  padding-top: 12px;

  details { flex: 1; min-width: 0; }
  dl {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(160px, 100%), 1fr));
    gap: 16px;
    margin-top: 12px;
    font-variant-numeric: tabular-nums;
    overflow-wrap: anywhere;
  }
  dt { color: var(--service-text-muted); font-size: 13px; }
  dd { margin-top: 4px; }
`;
