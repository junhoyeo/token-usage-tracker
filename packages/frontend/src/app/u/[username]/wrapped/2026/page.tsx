import type { Metadata } from "next";
import Link from "next/link";
import { notFound, permanentRedirect, redirect } from "next/navigation";
import { Navigation } from "@/components/layout/Navigation";
import { TOKSCALE_X_HANDLE } from "@/lib/community";
import { getPublicOrigin } from "@/lib/seo/urls";
import { cardSizes, wrappedPath } from "@/lib/wrapped/card";
import { getCharacter } from "@/lib/wrapped/character";
import { loadWrapped } from "@/lib/wrapped/load";
import WrappedClient from "./WrappedClient";

type Props = { params: Promise<{ username: string }> };

function wrappedUrl(username: string) {
  return getPublicOrigin() + wrappedPath(username);
}

export async function generateMetadata({ params }: Props): Promise<Metadata> {
  const { username } = await params;
  const url = wrappedUrl(username);
  const title = `@${username}’s Wrapped 2026 | Tokscale`;
  const description = `A year of coding with AI, in @${username}’s public Tokscale stats.`;
  const images = [{ url: `${url}/card`, ...cardSizes.wide, type: "image/jpeg", alt: title }];
  return {
    title,
    description,
    alternates: { canonical: url },
    openGraph: { title, description, url, images, type: "website", siteName: "Tokscale" },
    twitter: { card: "summary_large_image", site: TOKSCALE_X_HANDLE, title, description, images },
  };
}

export default async function WrappedPage({ params }: Props) {
  const { username } = await params;
  const result = await loadWrapped(username);
  if (result.kind === "redirect") {
    const path = wrappedPath(result.username);
    if (result.status === 308) permanentRedirect(path);
    redirect(path);
  }
  if (result.kind === "notFound") notFound();
  if (result.kind === "empty") {
    return (
      <div className="service-page-shell">
        <Navigation />
        <main id="main-content" className="service-main">
          <section className="legal-prose">
            <h1>Wrapped 2026</h1>
            <p>@{result.username} has no public usage for 2026 yet.</p>
            <Link href={`/u/${encodeURIComponent(result.username)}`} prefetch={false}>Back to profile</Link>
          </section>
        </main>
      </div>
    );
  }
  const { tokens, cost, rank, rankedUsers, activeDays, longestStreak, biggestDay, agentCount } = result.stats;
  return (
    <WrappedClient
      stats={{ username, tokens, cost, rank, rankedUsers, activeDays, longestStreak, biggestDay, agentCount }}
      character={getCharacter(result.stats)}
      shareUrl={wrappedUrl(username)}
    />
  );
}
