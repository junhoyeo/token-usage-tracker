/** @vitest-environment jsdom */

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { toast } from "react-toastify";
import WrappedClient from "@/app/u/[username]/wrapped/2026/WrappedClient";
import { ProfileOverview } from "@/components/profile/ProfileOverview";

vi.mock("@/components/layout/Navigation", () => ({ Navigation: () => null }));
vi.mock("@/components/profile/ProfileEmbedDialog", () => ({ ProfileEmbedDialog: () => null }));
vi.mock("react-toastify", () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

const shareUrl = "https://tokscale.ai/u/ada/wrapped/2026";
const stats = {
  username: "ada", tokens: 12345, cost: 42.5, activeDays: 2, longestStreak: 1,
  biggestDay: 12000, agentCount: 2,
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
      character={{ name: "The Architect", line: "One day at a time." }}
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
  it("links the public profile to its Wrapped page", () => {
    render(
      <ProfileOverview
        user={{ username: "ada", displayName: "A", avatarUrl: null, rank: null }}
        stats={{
          totalTokens: 12345, totalCost: 42.5, activeDays: 2,
          inputTokens: 12345, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0,
        }}
      />,
    );
    expect(screen.getByRole("link", { name: "Wrapped 2026" }).getAttribute("href"))
      .toBe("/u/ada/wrapped/2026");
  });

  it("keeps the download in sync with the preview and copies the page URL", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    showCard();
    expect(screen.getByRole("img").getAttribute("src")).toBe("/u/ada/wrapped/2026/card?format=wide&theme=dark");
    fireEvent.click(screen.getByText("Story"));
    fireEvent.click(screen.getByText("Light"));
    const src = "/u/ada/wrapped/2026/card?format=story&theme=light";
    expect(screen.getByRole("img").getAttribute("src")).toBe(src);
    const download = screen.getByRole("link", { name: "Download JPEG" });
    expect(download.getAttribute("href")).toBe(src);
    expect(download.getAttribute("download")).toMatch(/story-light\.jpg$/);
    fireEvent.click(screen.getByText("Copy link"));
    await waitFor(() => expect(toast.success).toHaveBeenCalled());
    expect(writeText).toHaveBeenCalledWith(shareUrl);
  });

  it("defaults to story on mobile and respects a manual format choice", () => {
    showCard({ small: true });
    expect(screen.getByRole("img").getAttribute("width")).toBe("1080");
    fireEvent.click(screen.getByText("Wide"));
    expect(screen.getByRole("img").getAttribute("width")).toBe("1600");
    expect(screen.getByRole("img").parentElement?.querySelector("source")).toBeNull();
  });

  it("presents Mythic as a distinction alongside Legendary and the character", () => {
    showCard({ rank: 3, rankedUsers: 1000 });
    const alt = screen.getByRole("img").getAttribute("alt");
    expect(alt).toContain("@ada’s Wrapped 2026");
    expect(alt).toContain("Character: The Architect");
    expect(alt).toContain("Rank: #3 of 1,000");
    expect(alt).toContain("Rarity: Legendary");
    expect(alt).toContain("Distinction: Mythic (top 3)");
    fireEvent.click(screen.getByText("2026 stats"));
    expect(screen.getByText("The Architect")).toBeTruthy();
    expect(screen.getByText("#3 of 1,000")).toBeTruthy();
    expect(screen.getByText(/^Legendary/)).toBeTruthy();
    expect(screen.getByText("Mythic (top 3)")).toBeTruthy();
  });

  it("shows the annual tier independently of the character", () => {
    showCard({ rank: 50, rankedUsers: 1000 });
    const alt = screen.getByRole("img").getAttribute("alt");
    expect(alt).toContain("Character: The Architect");
    expect(alt).toContain("Rarity: Epic (top 5%)");
    expect(alt).not.toContain("Mythic");
    expect(screen.getByText("Epic (top 5%)")).toBeTruthy();
    expect(screen.queryByText("Distinction")).toBeNull();
  });

  it("keeps a known rank without assigning rarity when the population is missing", () => {
    showCard({ rank: 2 });
    expect(screen.getByText("#2")).toBeTruthy();
    expect(screen.queryByText("Rarity")).toBeNull();
    expect(screen.getByRole("img").getAttribute("alt")).not.toMatch(/Rarity|Mythic/);
  });

  it("offers retry, exact stats and manual copying when browser actions fail", async () => {
    showCard();
    const alt = screen.getByRole("img").getAttribute("alt");
    expect(alt).toContain("Unranked");
    expect(alt).not.toMatch(/Rarity|Mythic/);
    fireEvent.error(screen.getByRole("img"));
    expect(screen.queryByText("Download JPEG")).toBeNull();
    expect(screen.getByText("12,345").closest("details")?.open).toBe(true);
    expect(screen.getByText("$42.50")).toBeTruthy();
    expect(screen.getByText("Unranked")).toBeTruthy();
    expect(screen.queryByText("Rarity")).toBeNull();
    expect(screen.getByText("The Architect")).toBeTruthy();
    fireEvent.click(screen.getByText("Try again"));
    expect(screen.getByRole("img")).toBeTruthy();
    fireEvent.click(screen.getByText("Copy link"));
    expect(await screen.findByDisplayValue(shareUrl)).toBeTruthy();
  });
});
