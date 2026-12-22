// @vitest-environment jsdom
import type { ReactNode } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { EventPage, eventSeoTitle } from "@/app/(main)/capital/_components/EventPage";
import { eventOgSourceLabel } from "@/app/(main)/capital/_components/eventOg";
import { generateMetadata } from "@/app/(main)/capital/deals/[slug]/page";
import { ledger } from "@/lib/capital/ledger";

vi.mock("@/app/(main)/capital/_components/CapitalShell", () => ({
  CapitalShell: ({ children }: { children: ReactNode }) => <main>{children}</main>,
}));

const event = (slug: string) => ledger.getEvent(slug)!;
const render = (slug: string) => new DOMParser().parseFromString(renderToStaticMarkup(<EventPage e={event(slug)} />), "text/html");
/** Label and value of each fact under the title. */
const stats = (document: Document) =>
  [...document.querySelectorAll("header dl > div")].map((stat) => [...stat.children].map((node) => node.textContent));

describe("event pages", () => {
  it("keeps an event source on OG cards that have no headline value", () => {
    const nscale = event("nscale-s-1-2026");
    expect(nscale.headline).toBeNull();
    expect(eventOgSourceLabel(nscale)).toBe(`SOURCE: ${nscale.sources[0].publisher.toUpperCase()}`);
  });

  it("names the sources of the values an OG card shows, not of an omitted headline", () => {
    // The $110B headline is counted elsewhere and left off the card; SoftBank's own filing backs one shown value.
    const openai = event("openai-funding-2026-02");
    expect(openai.headline?.countedElsewhere).toBe(true);
    expect(eventOgSourceLabel(openai)).toBe("SOURCES: OPENAI, SOFTBANK GROUP");
  });

  it("shows Mistral's step-up as a lower bound, with its formula", () => {
    expect(stats(render("mistral-series-d-2026"))).toContainEqual(["Step-up vs Series C", ">1.79x", ">€21B ÷ €11.7B"]);
  });

  it("leads the Cerebras agreement with its contract, not its working-capital loan", async () => {
    const cerebras = event("cerebras-openai-2025");
    expect(cerebras.tag).toBe("Compute");
    const title = "OpenAI and Cerebras inference compute agreement: >$20B (Dec 2025)";
    expect(eventSeoTitle(cerebras)).toBe(title);
    const metadata = await generateMetadata({ params: Promise.resolve({ slug: cerebras.slug }) });
    expect(metadata.title).toBe(`${title} | Tokscale`);
    expect(metadata.openGraph?.title).toBe(metadata.title);
    expect(metadata.twitter?.title).toBe(metadata.title);

    const [first, second] = stats(render(cerebras.slug));
    expect(first).toEqual(["Value of the multi-year deal", "more than $20B"]);
    expect(second[1]).toBe("$1B");
  });

  it("does not replace the financing headline when a round also has a compute commitment", () => {
    const original = event("cerebras-openai-2025");
    const financing = ledger.eventView({ ...original.event, id: "evt_test_financing", kind: "financing" });
    expect(financing.headline?.amount?.amount.measure).toBe("debt_raised");
    expect(financing.headline?.short).toBe("$1B");
    expect(event("anthropic-series-h-2026").headline?.amount?.amount.measure).toBe("equity_raised");
  });

  it.each(ledger.getEvents().map(({ slug }) => slug))("shows every number of %s next to its quote and source", (slug) => {
    const rows = [...render(slug).querySelectorAll('section[aria-labelledby="numbers"] li')];
    for (const { words, source, ...item } of [...event(slug).amounts, ...event(slug).quantities]) {
      const { quote } = "amount" in item ? item.amount : item.quantity;
      const row = rows.find((li) => li.querySelector("blockquote")!.textContent === `“${quote}”` && li.querySelector("a")!.href === source.url);
      expect([...(row?.querySelectorAll("dd") ?? [])].map((dd) => dd.textContent)).toContain(words);
    }
  });

  it("names investors by how they took part", () => {
    const parties = [...render("anthropic-series-h-2026").querySelectorAll("main > dl dt")].map((dt) => dt.textContent);
    expect(parties).toEqual(["Led by", "Co-led by", "Joined by"]);
  });
});
