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

function checkbox(name: RegExp) {
  return screen.getByRole("checkbox", { name }) as HTMLInputElement;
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
    expect(checkbox(/^LocalDocs Hidden$/).checked).toBe(true);
    expect(screen.queryByText("localdocs")).toBeNull();
    expect(checkbox(/^previous/).checked).toBe(true);
    expect(checkbox(/^Search Hidden$/).checked).toBe(false);

    fireEvent.click(checkbox(/^previous/));
    fireEvent.click(checkbox(/^Search/));
    fireEvent.click(button("Undo changes"));
    expect(checkbox(/^previous/).checked).toBe(true);
    expect(checkbox(/^Search/).checked).toBe(false);
    expect(button("Save visibility").disabled).toBe(true);

    fireEvent.click(checkbox(/^previous/));
    fireEvent.click(checkbox(/^Search/));
    const mcp = { hidden: ["localdocs", "search"], hideAll: false };
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...hidden, mcp, revision: "initial" });
    expect(screen.queryByText("previous")).toBeNull();
    expect(checkbox(/^Search/).checked).toBe(true);
    expect(button("Save visibility").disabled).toBe(true);
  });

  it("retains individual picks under Hide all and warns before restoring public display", async () => {
    const mcp = { hidden: ["docs"], hideAll: true };
    mount(Response.json({ ...noUsage, mcp: { ...mcp, names: ["Docs", "Search"], hideAll: false } }));
    await screen.findByText("Docs");
    const all = checkbox(/^Hide all MCP server names/);
    fireEvent.click(all);
    expect(checkbox(/^Search/).disabled).toBe(true);
    expect(checkbox(/^Search/).checked).toBe(true);
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden: empty, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...empty, mcp, revision: "initial" });

    fireEvent.click(all);
    expect(screen.getByRole("alert").textContent).toMatch(/public/);
    expect(checkbox(/^Docs/).checked).toBe(true);
    expect(checkbox(/^Search/).checked).toBe(false);
    expect(checkbox(/^Search/).disabled).toBe(false);
    fireEvent.click(button("Undo changes"));
    expect(all.checked).toBe(true);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("can hide future names before any submissions and retry a failed save", async () => {
    mount(Response.json({ ...noUsage, mcp: { names: [], hidden: [], hideAll: false } }));
    await screen.findByText("Hide all MCP server names");
    const all = checkbox(/^Hide all MCP server names/);
    expect(all.checked).toBe(false);
    fireEvent.click(all);
    fetchMock.mockResolvedValueOnce(Response.json({ error: "Please retry" }, { status: 500 }));
    fireEvent.click(button("Save visibility"));
    expect((await screen.findByRole("alert")).textContent).toContain("Please retry");
    expect(all.checked).toBe(true);
    expect(button("Save visibility").disabled).toBe(false);

    const mcp = { hidden: [], hideAll: true };
    fetchMock.mockResolvedValueOnce(Response.json({ success: true, revision: "saved", hidden: empty, mcp }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...empty, mcp, revision: "initial" });
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("omits unchanged MCP settings and adopts the current policy returned by the server", async () => {
    mount(Response.json({
      revision: "initial", hidden: empty,
      entries: { clients: [], models: [{ key: "test-model", tokens: 10, cost: 1 }] },
      mcp: { names: ["Docs"], hidden: [], hideAll: false },
    }));
    await screen.findByText("Docs");
    fireEvent.click(checkbox(/^Docs/));
    fireEvent.click(checkbox(/^Docs/));
    fireEvent.click(checkbox(/^test-model/));
    const hidden = { clients: [], models: ["test-model"] };
    fetchMock.mockResolvedValueOnce(Response.json({
      success: true, revision: "saved", hidden, mcp: { hidden: [], hideAll: true },
    }));
    fireEvent.click(button("Save visibility"));
    await screen.findByRole("status");
    expect(lastUpdate()).toEqual({ ...hidden, revision: "initial" });
    expect(checkbox(/^Hide all MCP server names/).checked).toBe(true);
    expect(checkbox(/^Docs/).disabled).toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("does not offer an empty policy if loading fails", async () => {
    mount(new Response(null, { status: 401 }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/load/i);
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(screen.queryByRole("button", { name: "Save visibility" })).toBeNull();
  });
});
