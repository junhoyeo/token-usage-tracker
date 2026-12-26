/** @vitest-environment jsdom */

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HiddenUsageSection } from "@/app/settings/HiddenUsageSection";

const empty = { clients: [], models: [] };
const noUsage = { revision: "initial", hidden: empty, entries: empty };
const fetchMock = vi.fn<typeof fetch>();

function mount(response: Response) {
  fetchMock.mockResolvedValueOnce(response);
  vi.stubGlobal("fetch", fetchMock);
  render(<HiddenUsageSection />);
}

function visibility(name: string) {
  return screen.getByRole("switch", { name: `Show ${name} publicly` }) as HTMLInputElement;
}

function button(name: string) {
  return screen.getByRole("button", { name }) as HTMLButtonElement;
}

function lastUpdate() {
  const [url, init] = fetchMock.mock.calls.at(-1)!;
  expect(url).toBe("/api/settings/hidden-usage");
  expect(init?.method).toBe("PUT");
  return JSON.parse(String(init?.body));
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  fetchMock.mockReset();
});

describe("HiddenUsageSection", () => {
  it("matches returning names by key, keeps old names editable and saves only hidden keys", async () => {
    const hidden = { clients: ["cli"], models: ["model"] };
    mount(Response.json({
      revision: "initial", hidden,
      entries: empty,
      mcp: { names: ["LocalDocs", "Search"], hidden: ["localdocs", "previous"], hideAll: false },
    }));
    await screen.findByText("LocalDocs");
    expect(visibility("MCP server LocalDocs").checked).toBe(false);
    expect(screen.queryByText("localdocs")).toBeNull();
    expect(visibility("MCP server previous").checked).toBe(false);
    expect(visibility("MCP server Search").checked).toBe(true);

    fireEvent.click(visibility("MCP server previous"));
    fireEvent.click(visibility("MCP server Search"));
    fireEvent.click(button("Undo changes"));
    expect(visibility("MCP server previous").checked).toBe(false);
    expect(visibility("MCP server Search").checked).toBe(true);
    expect(screen.queryByRole("button", { name: "Save visibility" })).toBeNull();

    fireEvent.click(visibility("MCP server previous"));
    fireEvent.click(visibility("MCP server Search"));
    const mcp = { hidden: ["localdocs", "search"], hideAll: false };
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...hidden, mcp, revision: "initial" });
    expect(screen.queryByText("previous")).toBeNull();
    expect(visibility("MCP server Search").checked).toBe(false);
    expect(screen.queryByRole("button", { name: "Save visibility" })).toBeNull();
  });

  it("retains individual picks while all names are hidden and warns before restoring public display", async () => {
    const mcp = { hidden: ["docs"], hideAll: true };
    mount(Response.json({ ...noUsage, mcp: { ...mcp, names: ["Docs", "Search"], hideAll: false } }));
    await screen.findByText("Docs");
    const all = visibility("MCP server names");
    fireEvent.click(all);
    expect(visibility("MCP server Search").disabled).toBe(true);
    expect(visibility("MCP server Search").checked).toBe(false);
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden: empty, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...empty, mcp, revision: "initial" });

    fireEvent.click(all);
    expect(screen.getByRole("alert").textContent).toMatch(/public/);
    expect(visibility("MCP server Docs").checked).toBe(false);
    expect(visibility("MCP server Search").checked).toBe(true);
    expect(visibility("MCP server Search").disabled).toBe(false);
    fireEvent.click(button("Undo changes"));
    expect(all.checked).toBe(false);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("can hide future names before any submissions and retry a failed save", async () => {
    mount(Response.json({ ...noUsage, mcp: { names: [], hidden: [], hideAll: false } }));
    await screen.findByText("Show MCP server names publicly");
    const all = visibility("MCP server names");
    expect(all.checked).toBe(true);
    fireEvent.click(all);
    fetchMock.mockResolvedValueOnce(Response.json({ error: "Please retry" }, { status: 500 }));
    fireEvent.click(button("Save visibility"));
    expect((await screen.findByRole("alert")).textContent).toContain("Please retry");
    expect(all.checked).toBe(false);
    expect(button("Save visibility").disabled).toBe(false);

    const mcp = { hidden: [], hideAll: true };
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden: empty, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...empty, mcp, revision: "initial" });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("omits unchanged MCP settings and adopts the server policy and revision on the next edit", async () => {
    mount(Response.json({
      revision: "initial", hidden: empty,
      entries: { clients: [], models: [{ key: "test-model", tokens: 10, cost: 1 }] },
      mcp: { names: ["Docs"], hidden: [], hideAll: false },
    }));
    await screen.findByText("Docs");
    fireEvent.click(visibility("MCP server Docs"));
    fireEvent.click(visibility("MCP server Docs"));
    fireEvent.click(visibility("model test-model"));
    const hidden = { clients: [], models: ["test-model"] };
    fetchMock.mockResolvedValueOnce(Response.json({
      success: true, revision: "saved", hidden, mcp: { hidden: [], hideAll: true },
    }));
    fireEvent.click(button("Save visibility"));
    expect(visibility("model test-model").disabled).toBe(true);
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...hidden, revision: "initial" });
    expect(visibility("MCP server names").checked).toBe(false);
    expect(visibility("MCP server Docs").disabled).toBe(true);

    fireEvent.click(visibility("model test-model"));
    fetchMock.mockResolvedValueOnce(Response.json({ error: "Reload the page" }, { status: 409 }));
    fireEvent.click(button("Save visibility"));
    expect((await screen.findByRole("alert")).textContent).toMatch(/Reload/);
    expect(lastUpdate()).toEqual({ ...empty, revision: "saved" });
    expect(fetchMock).toHaveBeenCalledTimes(3);
    fireEvent.click(button("Undo changes"));
    expect(visibility("model test-model").checked).toBe(false);
  });

  it("keeps hidden models accessible while filtering and saves edits from all groups together", async () => {
    const models = Array.from({ length: 20 }, (_, i) => ({
      key: `model-${i}`, tokens: 10, cost: 1, clients: ["claude"],
    }));
    mount(Response.json({
      revision: "initial",
      hidden: { clients: ["old-client"], models: ["old-model"] },
      entries: { clients: [{ key: "claude", tokens: 1000, cost: 20 }], models },
      mcp: { names: ["Docs"], hidden: [], hideAll: false },
    }));
    const filter = await screen.findByRole("searchbox", { name: "Filter models" });
    const list = screen.getByRole("group", { name: "Models" });
    list.scrollTop = 160;
    fireEvent.change(filter, { target: { value: "MODEL-19" } });
    expect(list.scrollTop).toBe(0);
    expect(screen.getByText("1 of 21")).toBeTruthy();
    expect(screen.queryByText("model-1")).toBeNull();
    expect(screen.getByText("10 tokens · $1.00 · Claude Code")).toBeTruthy();
    expect(visibility("model old-model").checked).toBe(false);
    fireEvent.click(visibility("model model-19"));
    fireEvent.click(visibility("client Claude Code"));
    fireEvent.click(visibility("client old-client"));
    fireEvent.click(visibility("MCP server Docs"));

    const hidden = { clients: ["claude"], models: ["old-model", "model-19"] };
    const mcp = { hidden: ["docs"], hideAll: false };
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...hidden, revision: "initial", mcp });
    expect(screen.queryByText("old-client")).toBeNull();
    expect(visibility("model model-19").checked).toBe(false);
  });

  it("does not offer an empty policy if loading fails", async () => {
    mount(new Response(null, { status: 401 }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/load/i);
    expect(screen.queryByRole("switch")).toBeNull();
    expect(screen.queryByRole("button", { name: "Save visibility" })).toBeNull();
  });
});
