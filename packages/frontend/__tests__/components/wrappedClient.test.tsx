/** @vitest-environment jsdom */

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { toast } from "react-toastify";
import WrappedClient from "@/app/u/[username]/wrapped/2026/WrappedClient";
import ProfilePageClient from "@/app/u/[username]/ProfilePageClient";

vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("@/components/layout/PublicFooter", () => ({ PublicFooter: () => null }));
vi.mock("@/components/layout/Navigation", () => ({ Navigation: () => null }));
vi.mock("@/components/profile/ProfileEmbedDialog", () => ({ ProfileEmbedDialog: () => null }));
vi.mock("react-toastify", () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

const shareUrl = "https://tokscale.ai/u/ada/wrapped/2026";
const stats = {
  username: "ada", tokens: 12345, cost: 42.5, activeDays: 2, longestStreak: 1,
  biggestDay: 12000, peakDate: "Dec 6", visibleTools: ["Claude Code", "Codex CLI"],
};

function showCard({ small = false, rank = null, rankedUsers = null }: {
  small?: boolean;
  rank?: number | null;
  rankedUsers?: number | null;
} = {}) {
  vi.stubGlobal("matchMedia", () => ({
    matches: small, addEventListener: vi.fn(), removeEventListener: vi.fn(),
  }));
  render(
    <WrappedClient
      stats={{ ...stats, rank, rankedUsers }}
      shareUrl={shareUrl}
    />,
  );
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

describe("Wrapped 2026", () => {
  it("links to the annual card between profile stats and tabs, regardless of the selected period", () => {
    render(
      <ProfilePageClient
        username="ada"
        initialData={{
          user: { id: "1", username: "ada", displayName: "A", avatarUrl: null, rank: null, createdAt: "2025-12-01" },
          stats: {
            totalTokens: 12345, totalCost: 42.5, activeDays: 2, submissionCount: 1, sessionCount: 2,
            inputTokens: 12345, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0,
          },
          period: "week", dateRange: { start: "2026-12-17", end: "2026-12-23" },
          updatedAt: null, clients: [], models: [], contributions: [],
        }}
      />,
    );
    const banner = screen.getByRole("link", { name: /Wrapped 2026/ });
    expect(banner.getAttribute("href")).toBe("/u/ada/wrapped/2026");
    const overview = screen.getByRole("region", { name: "A" });
    expect(overview.contains(banner)).toBe(false);
    expect(overview.compareDocumentPosition(banner) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    const models = screen.getByRole("tab", { name: "Models" });
    expect(banner.compareDocumentPosition(models) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    fireEvent.click(models);
    expect(screen.getByRole("link", { name: /Wrapped 2026/ })).toBe(banner);
  });

  it("keeps the download in sync with the preview and copies the page URL", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    showCard();
    expect(screen.getByRole("img").getAttribute("src")).toBe("/u/ada/wrapped/2026/card?format=wide&theme=dark&preview=1");
    fireEvent.click(screen.getByText("Story"));
    fireEvent.click(screen.getByText("Light"));
    const src = "/u/ada/wrapped/2026/card?format=story&theme=light";
    expect(screen.getByRole("img").getAttribute("src")).toBe(src + "&preview=1");
    const download = screen.getByRole("link", { name: "Download JPEG" });
    expect(download.getAttribute("href")).toBe(src);
    expect(download.getAttribute("download")).toMatch(/story-light\.jpg$/);
    fireEvent.click(screen.getByText("Copy link"));
    await waitFor(() => expect(toast.success).toHaveBeenCalled());
    expect(writeText).toHaveBeenCalledWith(shareUrl);
  });

  it("uses a single mascot style for previews and downloads", () => {
    showCard();
    expect(screen.queryByRole("group", { name: "Mascot style" })).toBeNull();
    expect(screen.getByRole("img").getAttribute("src")).not.toContain("coat=");
    expect(screen.getByRole("link", { name: "Download JPEG" }).getAttribute("href"))
      .toBe("/u/ada/wrapped/2026/card?format=wide&theme=dark");
  });

  it("keeps full links for a long handle on the preview and clipboard", async () => {
    const username = "a-very-long-username-with-39-characters";
    const url = `https://tokscale.ai/u/${username}/wrapped/2026`;
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    vi.stubGlobal("matchMedia", () => ({
      matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn(),
    }));
    render(<WrappedClient stats={{ ...stats, username, rank: 74, rankedUsers: 202 }} shareUrl={url} />);
    const footer = screen.getByRole("link", { name: /full profile/ });
    expect(footer.getAttribute("href")).toBe(`/u/${username}`);
    expect(screen.getByRole("img").getAttribute("alt")).toContain("The Speedrunner");
    fireEvent.click(screen.getByText("Copy link"));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(url));
  });

  it("includes the peak date and exact token count in both alt text and stats", () => {
    showCard();
    expect(screen.getByRole("img").getAttribute("alt")).toContain("Peak day: 12,000 tokens on Dec 6");
    fireEvent.click(screen.getByText("2026 stats"));
    expect(screen.getByText("12,000 tokens on Dec 6")).toBeTruthy();
  });

  it("identifies the public coding tools behind the count", () => {
    showCard();
    fireEvent.click(screen.getByText("2026 stats"));
    expect(screen.getByText("Coding tools on public profile")).toBeTruthy();
    expect(screen.getByText("Claude Code, Codex CLI")).toBeTruthy();
    expect(screen.getByRole("img").getAttribute("alt")).toContain("Claude Code, Codex CLI");
  });

  it("defaults to story on mobile and respects a manual format choice", () => {
    showCard({ small: true });
    expect(screen.getByRole("img").getAttribute("width")).toBe("1080");
    fireEvent.click(screen.getByText("Wide"));
    expect(screen.getByRole("img").getAttribute("width")).toBe("1600");
    expect(screen.getByRole("img").parentElement?.querySelector("source")).toBeNull();
  });

  it.each([
    [10, "Mythic", 1, "The Overlord"],
    [11, "Legendary", 5, "The Overlord"],
    [50, "Legendary", 5, "The Overlord"],
    [51, "Epic", 10, "The Machine"],
    [101, "Rare", 15, "The Architect"],
    [151, "Uncommon", 35, "The Collector"],
  ] as const)("shows rank #%i as %s in the image description and stats", (rank, name, percent, mascot) => {
    showCard({ rank, rankedUsers: 1000 });
    const alt = screen.getByRole("img").getAttribute("alt");
    const tier = `${name} (top ${percent}%)`;
    expect(alt).toContain("@ada’s Wrapped 2026");
    expect(alt).toContain(`Character: ${mascot}`);
    expect(alt).toContain(`Rank: #${rank} of 1,000`);
    expect(alt).toContain(`Rarity: ${tier}`);
    fireEvent.click(screen.getByText("2026 stats"));
    expect(screen.getByText(mascot)).toBeTruthy();
    expect(screen.getByText(`#${rank} of 1,000`)).toBeTruthy();
    expect(screen.getByText(tier)).toBeTruthy();
    expect(screen.queryByText("Distinction")).toBeNull();
  });

  it("keeps a known rank without assigning rarity when the population is missing", () => {
    showCard({ rank: 2 });
    expect(screen.getByText("#2")).toBeTruthy();
    expect(screen.queryByText("Rarity")).toBeNull();
    expect(screen.getByRole("img").getAttribute("alt")).not.toMatch(/Rarity|Mythic/);
  });

  it("recovers from a failed Story preview after a theme switch", () => {
    showCard({ small: true });
    fireEvent.error(screen.getByRole("img"));
    expect(screen.getByRole("alert")).toBeTruthy();
    expect(screen.getByRole("link", { name: "Download JPEG" }).getAttribute("href"))
      .toBe("/u/ada/wrapped/2026/card?format=story&theme=dark");
    fireEvent.click(screen.getByText("Light"));
    fireEvent.click(screen.getByText("Dark"));
    expect(screen.getByRole("img").getAttribute("src")).toContain("format=story&theme=dark&preview=1");
    expect(screen.getByRole("link", { name: "Download JPEG" }).getAttribute("href"))
      .toBe("/u/ada/wrapped/2026/card?format=story&theme=dark");
  });

  it("offers retry, exact stats and manual copying when browser actions fail", async () => {
    showCard();
    const alt = screen.getByRole("img").getAttribute("alt");
    expect(alt).toContain("Unranked");
    expect(alt).not.toMatch(/Rarity|Mythic/);
    fireEvent.error(screen.getByRole("img"));
    expect(screen.getByRole("link", { name: "Download JPEG" }).getAttribute("href"))
      .toBe("/u/ada/wrapped/2026/card?format=wide&theme=dark");
    expect(screen.getByText("12,345").closest("details")?.open).toBe(true);
    expect(screen.getByText("$42.50")).toBeTruthy();
    expect(screen.getByText("Unranked")).toBeTruthy();
    expect(screen.queryByText("Rarity")).toBeNull();
    expect(screen.getByText("Slopie", { selector: "dd" })).toBeTruthy();
    expect(screen.getByRole("link", { name: "Design by Slopie" }).getAttribute("href"))
      .toBe("https://github.com/HulkInTherapy/slopie");
    fireEvent.click(screen.getByText("Try again"));
    expect(screen.getByRole("img")).toBeTruthy();
    fireEvent.click(screen.getByText("Copy link"));
    expect(await screen.findByDisplayValue(shareUrl)).toBeTruthy();
  });
});
