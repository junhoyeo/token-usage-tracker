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
  biggestDay: 12000, rank: null, agentCount: 2, counts: [],
};

function showCard(small = false) {
  vi.stubGlobal("matchMedia", () => ({
    matches: small, addEventListener: vi.fn(), removeEventListener: vi.fn(),
  }));
  render(<WrappedClient stats={stats} character={{ name: "Ada", line: "Hello" }} shareUrl={shareUrl} />);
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
    showCard(true);
    expect(screen.getByRole("img").getAttribute("width")).toBe("1080");
    fireEvent.click(screen.getByText("Wide"));
    expect(screen.getByRole("img").getAttribute("width")).toBe("1600");
    expect(screen.getByRole("img").parentElement?.querySelector("source")).toBeNull();
  });

  it("offers retry, exact stats and manual copying when browser actions fail", async () => {
    showCard();
    fireEvent.error(screen.getByRole("img"));
    expect(screen.queryByText("Download JPEG")).toBeNull();
    expect(screen.getByText("12,345").closest("details")?.open).toBe(true);
    expect(screen.getByText("$42.50")).toBeTruthy();
    expect(screen.getByText("Unranked")).toBeTruthy();
    fireEvent.click(screen.getByText("Try again"));
    expect(screen.getByRole("img")).toBeTruthy();
    fireEvent.click(screen.getByText("Copy link"));
    expect(await screen.findByDisplayValue(shareUrl)).toBeTruthy();
  });
});
