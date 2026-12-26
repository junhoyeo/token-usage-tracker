/** @vitest-environment jsdom */

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DataPanel } from "@/app/settings/DataPanel";

const request = vi.fn<typeof fetch>();

beforeEach(() => {
  // jsdom does not yet implement the modal methods.
  Object.assign(HTMLDialogElement.prototype, {
    showModal(this: HTMLDialogElement) { this.open = true; },
    close(this: HTMLDialogElement) { this.open = false; },
  });
  vi.stubGlobal("fetch", request);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  request.mockReset();
});

function button(name: string) {
  return screen.getByRole("button", { name }) as HTMLButtonElement;
}

function acknowledgeWarnings() {
  fireEvent.click(button("Continue"));
  fireEvent.click(button("I understand"));
  return screen.getByRole("textbox") as HTMLInputElement;
}

describe("DataPanel", () => {
  it("requires both warnings, the correct phrase, and a final confirmation before deleting data", async () => {
    const onDataDeleted = vi.fn();
    request.mockResolvedValueOnce(Response.json({ success: true }));
    render(<DataPanel onDataDeleted={onDataDeleted} />);
    fireEvent.click(button("Delete data"));
    const dialog = screen.getByRole("alertdialog", { name: "Delete submitted data?" });
    expect(document.activeElement).toBe(button("Cancel"));
    expect(screen.queryByRole("textbox")).toBeNull();
    fireEvent.click(button("Continue"));
    expect(dialog.textContent).toContain("API tokens stay intact");
    expect(screen.queryByRole("textbox")).toBeNull();
    fireEvent.click(button("I understand"));

    const input = screen.getByRole("textbox", { name: /delete my data/ }) as HTMLInputElement;
    expect(document.activeElement).toBe(input);
    fireEvent.change(input, { target: { value: "delete my account" } });
    expect(button("Delete permanently").disabled).toBe(true);
    fireEvent.submit(input.form!);
    fireEvent.change(input, { target: { value: " DELETE MY DATA " } });
    expect(request).not.toHaveBeenCalled();
    fireEvent.click(button("Delete permanently"));

    await screen.findByRole("status");
    expect(request).toHaveBeenCalledExactlyOnceWith("/api/settings/submitted-data", { method: "DELETE" });
    expect(onDataDeleted).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("discards the phrase and resets both warnings on cancel or Escape", () => {
    render(<DataPanel onDataDeleted={vi.fn()} />);
    fireEvent.click(button("Delete account"));
    const input = acknowledgeWarnings();
    fireEvent.change(input, { target: { value: "delete my account" } });
    fireEvent.click(button("Cancel"));
    fireEvent.click(button("Delete account"));
    expect(acknowledgeWarnings().value).toBe("");
    fireEvent(screen.getByRole("alertdialog"), new Event("cancel", { cancelable: true }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(request).not.toHaveBeenCalled();
  });

  it("locks pending account deletion, allows retry after failure, and redirects only after success", async () => {
    const onDataDeleted = vi.fn();
    vi.stubGlobal("location", { href: "/settings" });
    let respond!: (response: Response) => void;
    request.mockReturnValueOnce(new Promise<Response>((resolve) => { respond = resolve; }));
    render(<DataPanel onDataDeleted={onDataDeleted} />);
    fireEvent.click(button("Delete account"));
    const dialog = screen.getByRole("alertdialog");
    const input = acknowledgeWarnings();
    fireEvent.change(input, { target: { value: "delete my data" } });
    expect(button("Delete permanently").disabled).toBe(true);
    fireEvent.change(input, { target: { value: "delete my account" } });
    fireEvent.click(button("Delete permanently"));
    expect(button("Cancel").disabled).toBe(true);
    expect(input.disabled).toBe(true);
    fireEvent.submit(input.form!);
    fireEvent(dialog, new Event("cancel", { cancelable: true }));
    fireEvent.click(dialog);
    expect(screen.getByRole("alertdialog")).toBe(dialog);
    expect(request).toHaveBeenCalledExactlyOnceWith("/api/settings/account", { method: "DELETE" });

    respond(new Response(null, { status: 500 }));
    await screen.findByRole("alert");
    expect(window.location.href).toBe("/settings");
    request.mockResolvedValueOnce(Response.json({ success: true }));
    fireEvent.click(button("Delete permanently"));
    await waitFor(() => expect(window.location.href).toBe("/"));
    expect(onDataDeleted).not.toHaveBeenCalled();
  });
});
