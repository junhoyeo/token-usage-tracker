"use client";

import Link from "next/link";
import { useState, useSyncExternalStore } from "react";
import { toast } from "react-toastify";
import styled from "styled-components";
import { Navigation } from "@/components/layout/Navigation";
import { cardSizes, wrappedPath, type CardFormat, type CardTheme } from "@/lib/wrapped/card";
import { signature } from "@/lib/wrapped/signature";
import { getCharacter } from "@/lib/wrapped/character";
import type { WrappedStats } from "@/lib/wrapped/stats";

interface WrappedProps {
  stats: Omit<WrappedStats, "counts">;
  shareUrl: string;
}

const mobile = "(max-width: 639px)";

function subscribe(listener: () => void) {
  const query = window.matchMedia(mobile);
  query.addEventListener("change", listener);
  return () => query.removeEventListener("change", listener);
}

export default function WrappedClient({ stats, shareUrl }: WrappedProps) {
  const small = useSyncExternalStore(subscribe, () => window.matchMedia(mobile).matches, () => null);
  const [choice, setChoice] = useState<CardFormat>();
  const [theme, setTheme] = useState<CardTheme>("dark");
  const [failed, setFailed] = useState<string | null>(null);
  const [manualCopy, setManualCopy] = useState(false);
  const format = choice ?? (small ? "story" : "wide");
  const profile = `/u/${encodeURIComponent(stats.username)}`;
  const card = (size: CardFormat) => `${wrappedPath(stats.username)}/card?format=${size}&theme=${theme}`;
  const preview = (size: CardFormat) => card(size) + "&preview=1";
  const src = preview(format);

  // The picture may have selected Story and already failed before React
  // attached its handlers. Use the browser's selection, not the SSR fallback.
  function imageError(image: HTMLImageElement) {
    const url = new URL(image.currentSrc || image.src);
    setFailed(url.pathname + url.search);
  }

  function download(size: CardFormat) {
    return (
      <a href={card(size)} data-size={small === null ? size : undefined}
        download={`tokscale-${stats.username}-wrapped-2026-${size}-${theme}.jpg`}>
        Download JPEG
      </a>
    );
  }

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

  const character = getCharacter(stats);
  const { rarity } = character;
  const rank = stats.rank === null ? "Unranked" : `#${stats.rank.toLocaleString("en-US")}`;
  const standing = rarity && stats.rankedUsers !== null
    ? `${rank} of ${stats.rankedUsers.toLocaleString("en-US")}`
    : rank;
  const tier = rarity?.topPercent != null ? `${rarity.name} (top ${rarity.topPercent}%)` : rarity?.name;
  const identity = [
    ["Character", character.name],
    ["Rank", standing],
    ...(tier ? [["Rarity", tier]] : []),
  ];
  const facts = [
    ...identity,
    ["Tokens", stats.tokens.toLocaleString("en-US")],
    ["Estimated cost", stats.cost.toLocaleString("en-US", { style: "currency", currency: "USD" })],
    ["Active days", stats.activeDays],
    ["Longest streak", `${stats.longestStreak} ${stats.longestStreak === 1 ? "day" : "days"}`],
    ["Peak day", stats.peakDate
      ? `${stats.biggestDay.toLocaleString("en-US")} ${stats.biggestDay === 1 ? "token" : "tokens"} on ${stats.peakDate}`
      : "No token activity"],
    ["Coding tools on public profile", stats.visibleTools.length
      ? stats.visibleTools.join(", ")
      : "None shown"],
  ] as const;
  const description = facts.map(([label, value]) => `${label}: ${value}.`).join(" ");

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
              <button key={size} type="button" aria-pressed={format === size} onClick={() => { setFailed(null); setChoice(size); }}>
                {size === "wide" ? "Wide" : "Story"}
              </button>
            ))}
          </div>
          <div role="group" aria-label="Card theme">
            {(["dark", "light"] as const).map((mode) => (
              <button key={mode} type="button" aria-pressed={theme === mode} onClick={() => { setFailed(null); setTheme(mode); }}>
                {mode === "dark" ? "Dark" : "Light"}
              </button>
            ))}
          </div>
        </Toolbar>
        {failed === src ? (
          <ErrorMessage role="alert">
            Couldn’t load the preview.
            <button type="button" onClick={() => setFailed(null)}>Try again</button>
          </ErrorMessage>
        ) : (
          <Preview data-format={format} data-auto={!choice}>
            <picture>
              {/* Only request the matching preview, even before hydration. */}
              {!choice && <source media={mobile} srcSet={preview("story")} {...cardSizes.story} />}
              <img
                src={src}
                fetchPriority="high"
                decoding="async"
                ref={image => {
                  if (image?.complete && !image.naturalWidth) imageError(image);
                }}
                {...cardSizes[format]}
                alt={`@${stats.username}’s Wrapped 2026. ${description}`}
                onError={event => imageError(event.currentTarget)}
              />
            </picture>
            <Link href={profile} prefetch={false} aria-label={`Open @${stats.username}’s full profile`} />
          </Preview>
        )}
        <Actions>
          {/* Match the picture's media query while JS is still loading. */}
          {small === null ? <>{download("wide")}{download("story")}</> : download(format)}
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
          <a href="https://github.com/HulkInTherapy/slopie" aria-label="Design by Slopie">
            Design by
            <svg viewBox={`0 0 ${signature.width} ${signature.height}`} aria-hidden="true">
              <g transform="translate(0 11) rotate(-3)" stroke="currentColor" strokeLinecap="round" strokeLinejoin="round">
                <path d={signature.strokes} fill="none" strokeWidth={signature.strokeWidth} />
                <path d={signature.flourishes} fill="currentColor" strokeWidth="1.6" />
              </g>
            </svg>
          </a>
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
  gap: clamp(4px, 1.4vw, 12px);
  flex-wrap: wrap;

  div {
    display: flex;
    border: 1px solid var(--service-border-strong);
    border-radius: 8px;
  }

  button {
    border: 0;
    border-radius: 7px;
    color: var(--service-text-muted);
    padding: 0 clamp(5px, 1.65vw, 16px);
    @media (max-width: 440px) { font-size: 13px; }
    &[aria-pressed="true"] {
      background: var(--service-accent-soft);
      color: var(--service-focus);
      font-weight: 600;
    }
  }
`;

const Preview = styled.div`
  position: relative;
  width: 100%;
  margin-inline: auto;
  &[data-format="story"] { max-width: clamp(280px, 41svh, 432px); }
  @media ${mobile} {
    &[data-auto="true"] { max-width: clamp(280px, 41svh, 432px); }
  }
  picture, img { display: block; }
  img {
    width: 100%;
    height: auto;
    border-radius: 16px;
    background: var(--service-surface);
  }
  /* Only the printed profile address links out. */
  && > a {
    position: absolute;
    left: 4%;
    bottom: 1%;
    width: 34%;
    height: 8%;
    min-height: 0;
    border-radius: 4px;
    &:hover { background: #92baff20; }
  }
  &[data-format="story"] > a { width: 60%; height: 4.8%; bottom: 0.8%; }
  @media ${mobile} {
    &[data-auto="true"] > a { width: 60%; height: 4.8%; bottom: 0.8%; }
  }
`;

const Actions = styled.div`
  display: flex;
  justify-content: center;
  gap: 8px;

  a[data-size="story"] { display: none; }
  @media ${mobile} {
    a[data-size="wide"] { display: none; }
    a[data-size="story"] { display: inline-flex; }
  }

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

  && > a { display: inline-flex; align-items: center; gap: 6px; font-size: 13px; white-space: nowrap; }
  svg { width: 72px; color: var(--service-text); }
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
