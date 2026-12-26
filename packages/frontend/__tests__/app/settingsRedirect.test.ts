import { NextRequest } from "next/server";
import { describe, expect, it } from "vitest";
import { middleware } from "../../middleware";

describe("settings sign-in links", () => {
  it.each([
    ["?section=visibility", "/settings?section=visibility"],
    ["?section=data&other=private", "/settings?section=data"],
    ["?section=invalid", "/settings"],
  ])("returns to the requested settings section for %s", (query, destination) => {
    const response = middleware(new NextRequest(`https://example.com/settings${query}`));
    const login = new URL(response.headers.get("location")!);
    expect(login.pathname).toBe("/api/auth/github");
    expect(login.searchParams.get("returnTo")).toBe(destination);
  });
});
