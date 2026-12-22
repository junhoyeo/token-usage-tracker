import { describe, expect, it } from "vitest";
import { fixtureCoverage, fixtureModels } from "@/lib/explore/fixtures";
import { buildHomeModels } from "@/lib/explore/home";

const cells = (path: string) => [...path.matchAll(/h(\d+)/g)].reduce((sum, [, length]) => sum + Number(length), 0);

describe("home models", () => {
  const coverage = fixtureCoverage("30d");
  const rows = fixtureModels("30d");

  it("takes the most used model of each lab and draws one cell per person", () => {
    const data = buildHomeModels(rows, coverage)!;
    expect(data.models.map((model) => model.key)).toEqual([
      "claude-opus-5",
      "gpt-5.6-sol",
      "gemini-3-pro",
      "kimi-k3",
      "qwen-4-coder",
    ]);
    expect(data.peoplePerCell).toBe(1);
    for (const model of data.models) expect(cells(model.mark.cells)).toBe(model.activeUsers);
  });

  it("lets a cell stand for several people when there are too many", () => {
    const data = buildHomeModels(rows.map((row) => ({ ...row, activeUsers: row.activeUsers * 10 })), coverage)!;
    expect(data.peoplePerCell).toBe(4);
    expect(cells(data.models[0].mark.cells)).toBe(Math.round((rows[0].activeUsers * 10) / 4));
  });

  it("is empty without models", () => {
    expect(buildHomeModels([], coverage)).toBeNull();
  });
});
