/** @vitest-environment jsdom */

import { useState } from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  DevicesPanel,
  TokensPanel,
  type ApiToken,
  type SettingsDevice,
} from "@/app/settings/AccessPanels";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const button = (name: string) => screen.getByRole("button", { name });
const token = { id: "token-1", name: "Builds", createdAt: "2026-01-01T12:00:00Z", lastUsedAt: null };
const secret = "test-only-secret";

function Tokens() {
  const [tokens, setTokens] = useState<ApiToken[]>([]);
  return (
    <>
      <TokensPanel tokens={tokens} setTokens={setTokens} />
      <pre data-testid="metadata">{JSON.stringify(tokens)}</pre>
    </>
  );
}

async function issueToken() {
  const request = vi.fn().mockResolvedValueOnce(Response.json({ token: { ...token, token: secret } }));
  vi.stubGlobal("fetch", request);
  render(<Tokens />);
  fireEvent.change(screen.getByLabelText("Token name"), { target: { value: token.name } });
  fireEvent.click(button("Create token"));
  const field = await screen.findByDisplayValue(secret) as HTMLInputElement;
  return { request, field };
}

describe("API tokens", () => {
  it("keeps secrets out of the list and allows retrying a blocked clipboard copy", async () => {
    const writeText = vi.fn().mockRejectedValueOnce(new Error("Blocked")).mockResolvedValueOnce(undefined);
    vi.stubGlobal("navigator", { clipboard: { writeText } });
    const { request } = await issueToken();
    expect(request).toHaveBeenCalledWith("/api/settings/tokens", expect.objectContaining({
      method: "POST", body: JSON.stringify({ name: token.name }),
    }));
    expect(screen.getByTestId("metadata").textContent).toBe(JSON.stringify([token]));

    fireEvent.click(button("Copy"));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getByDisplayValue(secret)).toBeTruthy();
    fireEvent.click(button("Copy"));
    expect(await screen.findByRole("status")).toBeTruthy();
    expect(writeText).toHaveBeenLastCalledWith(secret);
    expect(screen.queryByDisplayValue(secret)).toBeNull();
    expect(screen.getByText(token.name)).toBeTruthy();
  });

  it("hides the secret when the user manually copies the entire selection", async () => {
    const { field } = await issueToken();
    const clipboardData = { setData: vi.fn() };
    field.setSelectionRange(0, 3);
    fireEvent.copy(field, { clipboardData });
    expect(clipboardData.setData).not.toHaveBeenCalled();
    field.select();
    fireEvent.copy(field, { clipboardData });
    expect(clipboardData.setData).toHaveBeenCalledWith("text/plain", secret);
    expect(screen.queryByDisplayValue(secret)).toBeNull();
  });

  it("confirms a revoke and clears both the token and reveal only after a successful delete", async () => {
    vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValue(true);
    const { request } = await issueToken();
    request.mockResolvedValueOnce(new Response(null, { status: 500 })).mockResolvedValueOnce(Response.json({ success: true }));
    fireEvent.click(button("Revoke"));
    expect(request).toHaveBeenCalledTimes(1);
    fireEvent.click(button("Revoke"));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getByDisplayValue(secret)).toBeTruthy();
    fireEvent.click(button("Revoke"));
    expect(await screen.findByText("No API tokens yet.")).toBeTruthy();
    expect(request).toHaveBeenLastCalledWith(`/api/settings/tokens/${token.id}`, { method: "DELETE" });
    expect(screen.queryByDisplayValue(secret)).toBeNull();
  });
});

const device: SettingsDevice = {
  id: "device-1",
  deviceKey: "legacy-default",
  displayName: "Legacy submissions",
  customName: "Legacy submissions",
  activeDays: 1,
  totalCost: 3.5,
  totalTokens: 560,
  lastSubmittedAt: null,
};

function Devices() {
  const [devices, setDevices] = useState([device]);
  return <DevicesPanel devices={devices} setDevices={setDevices} />;
}

describe("Device names", () => {
  it("distinguishes an explicit fallback name from a reset and preserves usage", async () => {
    const request = vi.fn().mockResolvedValueOnce(Response.json({ device: { ...device, displayName: null } }));
    vi.stubGlobal("fetch", request);
    render(<Devices />);
    fireEvent.click(button("Rename"));
    const input = screen.getByLabelText("Device name") as HTMLInputElement;
    expect(input.value).toBe(device.customName);
    fireEvent.change(input, { target: { value: "  " } });
    fireEvent.click(button("Save"));
    expect(await screen.findByText(device.displayName)).toBeTruthy();
    expect(request).toHaveBeenCalledWith(`/api/settings/devices/${device.id}`, expect.objectContaining({
      method: "PATCH", body: JSON.stringify({ name: null }),
    }));
    expect(screen.getByText("560 tokens")).toBeTruthy();
    expect(screen.getByText("$3.50")).toBeTruthy();
    expect(screen.getByText("1 active day")).toBeTruthy();
    fireEvent.click(button("Rename"));
    const resetInput = screen.getByLabelText("Device name") as HTMLInputElement;
    expect(resetInput.value).toBe("");
    fireEvent.keyDown(resetInput, { key: "Escape" });
    expect(document.activeElement).toBe(button("Rename"));
    expect(request).toHaveBeenCalledTimes(1);
  });

  it("rejects control characters locally and trims a corrected name on save", async () => {
    const request = vi.fn().mockResolvedValueOnce(Response.json({ device: { ...device, displayName: "Laptop" } }));
    vi.stubGlobal("fetch", request);
    render(<Devices />);
    fireEvent.click(button("Rename"));
    const input = screen.getByLabelText("Device name");
    fireEvent.change(input, { target: { value: "Bad\u0007Name" } });
    fireEvent.click(button("Save"));
    expect(screen.getByRole("alert").textContent).toContain("control characters");
    expect(request).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "  Laptop  " } });
    fireEvent.click(button("Save"));
    expect(await screen.findByText("Laptop")).toBeTruthy();
    expect(request).toHaveBeenCalledWith(`/api/settings/devices/${device.id}`, expect.objectContaining({
      method: "PATCH", body: JSON.stringify({ name: "Laptop" }),
    }));
  });
});
