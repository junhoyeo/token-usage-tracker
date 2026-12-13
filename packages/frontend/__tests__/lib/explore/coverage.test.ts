import { describe, expect, it } from "vitest";
import { buildModelCatalog, buildPeriodRollup, type UsageFact } from "@/lib/explore/rollup";
import { resolveWindow } from "@/lib/explore/window";
import { describeCoverage } from "@/components/explore/format";
import { foldModelMixes } from "@/lib/benchmarks/usage";

describe("identified-model coverage", () => {
  it("includes scalar-only legacy tokens in the denominator", () => {
    const window = resolveWindow("30d", { firstDate: "2026-01-01", latestDate: "2026-10-19" }, "2026-10-19");
    const facts: UsageFact[] = [{ userId: "identified", client: "codex", model: "gpt-5.5", current: true,
      tokens: 100, cost: 1, input: 100, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 }];
    const users = [100, 900].map((tokens, i) => ({ userId: i ? "legacy" : "identified", username: `person-${i}`,
      displayName: null, avatarUrl: null, tokens, cost: 1, activeDays: 1, lastSubmittedAt: null }));
    const catalog = buildModelCatalog([{ client: "codex", model: "gpt-5.5", firstSeen: "2026-10-19", tokens: 100 }]);
    const { coverage } = buildPeriodRollup({ window, facts, users, catalog });
    expect(coverage.accounts).toBe(2);
    expect(coverage.modelIdentifiedShare).toBe(0.1);
    expect(describeCoverage(coverage).identified).toContain("10%");
  });

  it("counts identified tokens of hidden cells, which are not facts", () => {
    const window = resolveWindow("30d", { firstDate: "2026-01-01", latestDate: "2026-10-19" }, "2026-10-19");
    const facts: UsageFact[] = [{ userId: "hider", client: "codex", model: "gpt-5.5", current: true,
      tokens: 100, cost: 1, input: 100, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 }];
    const users = [{ userId: "hider", username: "hider", displayName: null, avatarUrl: null,
      tokens: 400, cost: 1, activeDays: 1, lastSubmittedAt: null }];
    const catalog = buildModelCatalog([{ client: "codex", model: "gpt-5.5", firstSeen: "2026-10-19", tokens: 100 }]);
    const { coverage, models } = buildPeriodRollup({ window, facts, users, catalog, hiddenIdentifiedTokens: 300 });
    expect(coverage.modelIdentifiedShare).toBe(1);
    expect(models).toEqual([expect.objectContaining({ key: "gpt-5.5", tokens: 100 })]);
  });

  it("keeps a hidden model in its client's row and the community mix, never under its name", () => {
    const window = resolveWindow("30d", { firstDate: "2026-01-01", latestDate: "2026-10-19" }, "2026-10-19");
    const fact = (model: string, tokens: number, modelHidden?: boolean): UsageFact => ({
      userId: "hider", client: "codex", model, current: true,
      tokens, cost: 1, input: tokens, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0,
      ...(modelHidden ? { modelHidden } : {}),
    });
    const facts = [fact("gpt-5.5", 100), fact("gpt-5-mini", 300, true)];
    const users = [{ userId: "hider", username: "hider", displayName: null, avatarUrl: null,
      tokens: 400, cost: 2, activeDays: 1, lastSubmittedAt: null }];
    const catalog = buildModelCatalog([
      { client: "codex", model: "gpt-5.5", firstSeen: "2026-10-19", tokens: 100 },
      { client: "codex", model: "gpt-5-mini", firstSeen: "2026-10-19", tokens: 300 },
    ]);
    const { coverage, models, agents, humans } = buildPeriodRollup({ window, facts, users, catalog });
    expect(coverage.modelIdentifiedShare).toBe(1);
    expect(models).toEqual([expect.objectContaining({ key: "gpt-5.5", tokens: 100 })]);
    expect(agents).toEqual([expect.objectContaining({ tokens: 400, activeUsers: 1 })]);
    expect(agents[0].topModels.map((model) => model.key)).toEqual(["gpt-5.5"]);
    expect(humans.flatMap((human) => human.topModels.map((model) => model.key))).toEqual(["gpt-5.5"]);

    const mixes = foldModelMixes(window, facts);
    expect(mixes.community.input).toBe(400);
    expect(Object.keys(mixes.byModel)).toEqual(["gpt-5.5"]);
  });
});
