import type { MetadataRoute } from "next";
import { ledger, type EventView } from "./ledger";
import { getOrgProfile } from "./ledger/profile";
import { absoluteUrl, capitalUrl, methodologyUrl } from "./urls";

/**
 * Sitemap entries for the capital section. app/sitemap.ts spreads these in.
 *
 * lastModified is a real content date, never the request time: the latest review or correction.
 * Pages without a primary source are left out, matching their robots metadata.
 */
const day = (date: string) => new Date(`${date.slice(0, 10)}T00:00:00.000Z`);
const eventModified = ({ event }: EventView) => day([event.reviewedAt, ...event.corrections.map((c) => c.date)].sort().at(-1)!);

export function capitalSitemapEntries(): MetadataRoute.Sitemap {
  const reviewed = day(ledger.reviewedAt());
  return [
    { url: capitalUrl(), lastModified: reviewed, changeFrequency: "weekly", priority: 0.8 },
    { url: methodologyUrl(), lastModified: reviewed, changeFrequency: "monthly", priority: 0.4 },
    ...ledger
      .getEvents()
      .filter((event) => event.indexable)
      .map((event) => ({ url: absoluteUrl(event.href), lastModified: eventModified(event), changeFrequency: "monthly" as const, priority: 0.6 })),
    ...ledger
      .getOrgs()
      .map((org) => getOrgProfile(org))
      .filter((profile) => profile.indexable)
      .map(({ org, reviewedAt }) => ({ url: absoluteUrl(org.href), lastModified: day(reviewedAt), changeFrequency: "weekly" as const, priority: 0.6 })),
  ];
}
