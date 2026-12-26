/** @vitest-environment jsdom */

import React from "react";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mockPush = vi.fn();

vi.mock("nextjs-toploader/app", () => ({
  // The wrapper creates a new router object each render but memoizes push.
  useRouter: () => ({ push: mockPush }),
}));

vi.mock("@/components/layout/Navigation", () => ({
  NAV_HEIGHT: 56,
  Navigation: () => <nav data-testid="nav" />,
}));

vi.mock("@/components/layout/PublicFooter", () => ({
  PublicFooter: () => <footer data-testid="footer" />,
}));

vi.mock("@/lib/useSettings", () => ({
  useSettings: () => ({
    timezone: "auto",
    setTimezone: vi.fn(),
    mounted: true,
  }),
}));

import SettingsClient from "@/app/settings/SettingsClient";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

beforeEach(() => {
  mockPush.mockReset();
  // jsdom has no layout; the frame starts behind the fixed header at y = 0.
  HTMLElement.prototype.scrollIntoView = vi.fn();
});

function mockSettingsFetch(options: {
  initialUser?: {
    id: string;
    username: string;
    displayName: string | null;
    displayNameCustom: boolean;
    avatarUrl: string | null;
    email: string | null;
  };
  patchHandler?: (body: Record<string, unknown>) => Response;
} = {}) {
  const initialUser = options.initialUser ?? {
    id: "user-1",
    username: "miguel",
    displayName: "GitHub Name",
    displayNameCustom: false,
    avatarUrl: null,
    email: "miguel@example.com",
  };

  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input.toString();

    if (url === "/api/auth/session") {
      return new Response(JSON.stringify({ user: initialUser }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }

    if (url === "/api/settings/hidden-usage") {
      return Response.json({
        revision: "initial",
        hidden: { clients: [], models: [] },
        entries: { clients: [], models: [] },
        mcp: { names: [], hidden: [], hideAll: false },
      });
    }

    if (url === "/api/settings/tokens") {
      return new Response(JSON.stringify({ tokens: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }

    if (url.startsWith("/api/users/") && url.endsWith("/devices")) {
      return new Response(JSON.stringify({ devices: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    }

    if (url === "/api/settings/profile" && init?.method === "PATCH") {
      const body = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
      if (options.patchHandler) {
        return options.patchHandler(body);
      }
      const nextName = (body.displayName as string | null) ?? null;
      return new Response(
        JSON.stringify({
          success: true,
          user: {
            ...initialUser,
            displayName: nextName,
            displayNameCustom: nextName !== null,
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }

    if (url === "/api/settings/profile/sync" && init?.method === "POST") {
      return new Response(
        JSON.stringify({
          user: {
            ...initialUser,
            displayName: "Synced From GitHub",
            displayNameCustom: false,
          },
          previousUsername: initialUser.username,
          usernameChanged: false,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }

    throw new Error(`Unexpected fetch: ${url}`);
  });

  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

describe("Settings navigation", () => {
  afterEach(() => {
    window.history.replaceState(null, "", "/settings");
  });

  async function expectSection(name: string) {
    await screen.findByRole("heading", { level: 1, name });
    const nav = within(screen.getByRole("navigation", { name: "Settings sections" }));
    const link = nav.getByRole("link", { name });
    expect(nav.getByRole("link", { current: "page" })).toBe(link);
    expect(window.location.pathname + window.location.search).toBe(link.getAttribute("href"));
  }

  async function renderSectionNav() {
    window.history.replaceState(null, "", "/settings");
    mockSettingsFetch();
    render(<SettingsClient />);
    return within(await screen.findByRole("navigation", { name: "Settings sections" }));
  }

  it("links to each section and follows browser back and forward", async () => {
    const nav = await renderSectionNav();
    for (const [name, path] of [
      ["Account", "/settings"],
      ["Visibility", "/settings?section=visibility"],
      ["Devices", "/settings?section=devices"],
      ["API tokens", "/settings?section=tokens"],
      ["Data controls", "/settings?section=data"],
    ]) {
      expect(nav.getByRole("link", { name }).getAttribute("href")).toBe(path);
    }
    const trigger = screen.getByRole("button", { name: "Choose settings section" });
    expect(trigger.getAttribute("aria-haspopup")).toBe("dialog");
    expect(screen.queryByRole("dialog")).toBeNull();

    await expectSection("Account");
    fireEvent.click(nav.getByRole("link", { name: "Devices" }));
    await expectSection("Devices");
    window.history.back();
    await expectSection("Account");
    window.history.forward();
    await expectSection("Devices");
  });

  it("moves keyboard focus between section links without changing the active page", async () => {
    const nav = await renderSectionNav();
    const account = nav.getByRole("link", { name: "Account" });
    const visibility = nav.getByRole("link", { name: "Visibility" });
    const data = nav.getByRole("link", { name: "Data controls" });
    account.focus();
    fireEvent.keyDown(account, { key: "ArrowDown" });
    expect(document.activeElement).toBe(visibility);
    fireEvent.keyDown(visibility, { key: "End" });
    expect(document.activeElement).toBe(data);
    fireEvent.keyDown(data, { key: "Home" });
    expect(document.activeElement).toBe(account);
    fireEvent.keyDown(account, { key: "ArrowUp" });
    expect(document.activeElement).toBe(data);
    await expectSection("Account");
  });

  it("supports visibility links and retains unsaved edits when switching sections", async () => {
    window.history.replaceState(null, "", "/settings?section=visibility");
    const fetchMock = mockSettingsFetch();
    render(<SettingsClient />);

    await expectSection("Visibility");
    const visibility = await screen.findByRole("switch", { name: "Show MCP server names publicly" });
    fireEvent.click(visibility);

    fireEvent.click(screen.getByRole("link", { name: "Account" }));
    await expectSection("Account");
    const input = screen.getByRole("textbox", { name: "Display name" });
    fireEvent.change(input, { target: { value: "Work in progress" } });
    fireEvent.click(screen.getByRole("button", { name: "Manage public visibility" }));
    await expectSection("Visibility");
    expect(document.activeElement).toBe(screen.getByRole("heading", { level: 1, name: "Visibility" }));
    expect(HTMLElement.prototype.scrollIntoView).toHaveBeenCalledWith({ block: "start" });
    const restored = screen.getByRole("switch", { name: "Show MCP server names publicly" });
    expect((restored as HTMLInputElement).checked).toBe(false);

    fireEvent.click(screen.getByRole("link", { name: "Account" }));
    await expectSection("Account");
    expect(screen.getByRole("textbox", { name: "Display name" })).toHaveProperty("value", "Work in progress");
    expect(fetchMock.mock.calls.filter(([path]) => path === "/api/settings/hidden-usage")).toHaveLength(1);
  });
});

describe("SettingsClient loading", () => {
  it("loads the session, tokens, and devices only once across rerenders", async () => {
    const fetchMock = mockSettingsFetch();
    const { rerender } = render(<SettingsClient />);

    const input = await screen.findByLabelText("Display name");
    fireEvent.change(input, { target: { value: "Unsaved draft" } });
    rerender(<SettingsClient />);

    for (const url of [
      "/api/auth/session",
      "/api/settings/tokens",
      "/api/users/miguel/devices",
    ]) {
      const calls = fetchMock.mock.calls.filter(([path]) => path === url);
      expect(calls, url).toHaveLength(1);
    }
    expect(mockPush).not.toHaveBeenCalled();
  });

  it("redirects signed-out visitors without fetching account settings", async () => {
    const fetchMock = mockSettingsFetch().mockResolvedValueOnce(
      Response.json({ user: null }),
    );
    render(<SettingsClient />);

    await waitFor(() => {
      expect(mockPush).toHaveBeenCalledWith("/api/auth/github?returnTo=%2Fsettings");
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });
});

describe("SettingsClient profile display name editor", () => {
  it("saves a custom display name and allows resetting back to GitHub", async () => {
    const fetchMock = mockSettingsFetch();

    render(<SettingsClient />);

    const input = (await screen.findByLabelText("Display name")) as HTMLInputElement;
    expect(input.value).toBe("GitHub Name");
    expect(screen.queryByRole("button", { name: "Reset" })).toBeNull();

    const saveButton = screen.getByRole("button", { name: "Save" }) as HTMLButtonElement;
    // Save is enabled for a GitHub-synced name so the user can lock it as custom.
    expect(saveButton.disabled).toBe(false);

    fireEvent.change(input, { target: { value: "  Custom Miguel  " } });
    fireEvent.click(saveButton);

    await waitFor(() => {
      expect(screen.getByRole("status").textContent).toBe(
        "Display name updated.",
      );
    });

    expect(input.value).toBe("Custom Miguel");
    expect(saveButton.disabled).toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/settings/profile",
      expect.objectContaining({
        method: "PATCH",
        body: JSON.stringify({ displayName: "Custom Miguel" }),
      }),
    );
    expect(screen.getByText("Custom Miguel")).toBeTruthy();

    // Editing clears the stale success banner.
    fireEvent.change(input, { target: { value: "Unsaved Draft" } });
    expect(screen.queryByRole("status")).toBeNull();
    expect(saveButton.disabled).toBe(false);

    // Sync from GitHub preserves an unsaved dirty input.
    fireEvent.click(screen.getByRole("button", { name: "Sync from GitHub" }));
    await waitFor(() => {
      expect(screen.getByRole("status").textContent).toBe(
        "Profile is up to date with GitHub.",
      );
    });
    expect(input.value).toBe("Unsaved Draft");

    // Save again to verify Reset flow.
    fireEvent.change(input, { target: { value: "Custom Miguel" } });
    fireEvent.click(saveButton);
    await waitFor(() => {
      expect(screen.getByRole("status").textContent).toBe(
        "Display name updated.",
      );
    });

    const resetButton = screen.getByRole("button", { name: "Reset" });
    fireEvent.click(resetButton);

    await waitFor(() => {
      expect(screen.getByRole("status").textContent).toContain(
        "Custom display name cleared.",
      );
    });

    expect(fetchMock).toHaveBeenCalledWith(
      "/api/settings/profile",
      expect.objectContaining({
        method: "PATCH",
        body: JSON.stringify({ displayName: null }),
      }),
    );
    expect(screen.queryByRole("button", { name: "Reset" })).toBeNull();
    expect(input.value).toBe("");
  });

  it("blocks control characters on the client before submitting", async () => {
    const fetchMock = mockSettingsFetch();

    render(<SettingsClient />);

    const input = await screen.findByLabelText("Display name");
    fireEvent.change(input, { target: { value: "Bad\u0007Name" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain(
      "control characters",
    );
    const patchCalls = fetchMock.mock.calls.filter(
      ([url, init]) => url === "/api/settings/profile" && init?.method === "PATCH",
    );
    expect(patchCalls).toHaveLength(0);
  });
});
