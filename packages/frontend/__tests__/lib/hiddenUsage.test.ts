import { describe, expect, it } from "vitest";
import {
  filterSourceBreakdown,
  normalizeHiddenUsage,
  parseHiddenUsage,
  type HiddenUsage,
} from "@/lib/hiddenUsage";

const cell = (tokens: number, cost: number) => ({
  tokens,
  cost,
  input: tokens / 2,
  output: tokens / 2,
  cacheRead: 0,
  cacheWrite: 0,
  reasoning: 0,
  messages: 1,
});

describe("normalizeHiddenUsage", () => {
  it("trims, deduplicates, sorts and folds client aliases", () => {
    expect(
      normalizeHiddenUsage({ clients: [" LMStudio", "kilocode", "kilo"], models: ["b", " a ", "b"] }),
    ).toEqual({ clients: ["kilo", "lmstudio"], models: ["a", "b"] });
  });

  it("keeps model ids case-sensitive", () => {
    expect(normalizeHiddenUsage({ clients: [], models: ["Qwen", "qwen"] })?.models).toEqual(["qwen", "Qwen"]);
  });

  it("returns null when nothing is hidden", () => {
    expect(normalizeHiddenUsage({ clients: [" "], models: [] })).toBeNull();
    expect(normalizeHiddenUsage(null)).toBeNull();
  });
});

describe("parseHiddenUsage", () => {
  it("reads the stored column and its JSON text", () => {
    const value = { clients: ["lmstudio"], models: [] };
    expect(parseHiddenUsage(value)).toEqual(value);
    expect(parseHiddenUsage(JSON.stringify(value))).toEqual(value);
  });

  it("ignores malformed values", () => {
    expect(parseHiddenUsage("{")).toBeNull();
    expect(parseHiddenUsage([])).toBeNull();
    expect(parseHiddenUsage({ clients: "lmstudio", models: [3] })).toBeNull();
    expect(parseHiddenUsage(undefined)).toBeNull();
  });
});

describe("filterSourceBreakdown", () => {
  const hidden: HiddenUsage = { clients: ["lmstudio"], models: ["local-x", "unknown"] };

  it("returns the input untouched without a hide list", () => {
    const breakdown = { claude: { ...cell(10, 1), models: { opus: cell(10, 1) } } };
    const result = filterSourceBreakdown(breakdown, null);
    expect(result.breakdown).toBe(breakdown);
    expect(result.changed).toBe(false);
  });

  it("returns the input object when nothing matches", () => {
    const breakdown = { claude: { ...cell(10, 1), models: { opus: cell(10, 1) } } };
    const result = filterSourceBreakdown(breakdown, hidden);
    expect(result.breakdown).toBe(breakdown);
    expect(result.changed).toBe(false);
    expect(result.hidden.tokens).toBe(0);
  });

  it("drops a hidden client with all of its totals", () => {
    const result = filterSourceBreakdown(
      {
        LMStudio: { ...cell(100, 0), models: { "qwen-mlx": cell(100, 0) } },
        claude: { ...cell(10, 1), models: { opus: cell(10, 1) } },
      },
      hidden,
    );
    expect(Object.keys(result.breakdown)).toEqual(["claude"]);
    expect(result.hidden).toMatchObject({ tokens: 100, cost: 0, input: 50, output: 50 });
    expect(result.changed).toBe(true);
  });

  it("takes a hidden model out of its client's totals", () => {
    const result = filterSourceBreakdown(
      { claude: { ...cell(50, 5), models: { opus: cell(40, 4), "local-x": cell(10, 1) } } },
      hidden,
    );
    // The hidden model's message comes off the client's count too.
    expect(result.breakdown).toEqual({
      claude: { ...cell(40, 4), messages: 0, models: { opus: cell(40, 4) } },
    });
    expect(result.hidden).toMatchObject({ tokens: 10, cost: 1, messages: 1 });
  });

  it("drops a client whose every model is hidden", () => {
    const result = filterSourceBreakdown(
      { claude: { ...cell(10, 1), models: { "local-x": cell(10, 1) } } },
      hidden,
    );
    expect(result.breakdown).toEqual({});
    expect(result.hidden.tokens).toBe(10);
  });

  it("keeps a client whose own totals exceed its hidden models", () => {
    const result = filterSourceBreakdown(
      { claude: { ...cell(50, 5), models: { "local-x": cell(10, 1) } } },
      hidden,
    );
    expect(result.breakdown).toEqual({
      claude: { ...cell(40, 4), messages: 0, models: {} },
    });
  });

  it("drops a client left with only float residue of cost", () => {
    const result = filterSourceBreakdown(
      { claude: { ...cell(0, 0.3), models: { "local-x": cell(0, 0.1), "local-y": cell(0, 0.2) } } },
      { clients: [], models: ["local-x", "local-y"] },
    );
    expect(result.breakdown).toEqual({});
  });

  it("keeps a visible model stored under the key __proto__", () => {
    const breakdown = JSON.parse(
      '{"claude":{"tokens":20,"cost":2,"models":{"__proto__":{"tokens":10,"cost":1},"local-x":{"tokens":10,"cost":1}}}}',
    );
    const result = filterSourceBreakdown(breakdown, hidden);
    const models = (result.breakdown as Record<string, { models: object }>).claude.models;
    expect(Object.keys(models)).toEqual(["__proto__"]);
  });

  it("matches a legacy entry by its modelId, or as unknown when unnamed", () => {
    const result = filterSourceBreakdown(
      {
        kilocode: cell(30, 0),
        cursor: { ...cell(20, 2), modelId: "local-x" },
        codex: { ...cell(5, 1), modelId: "gpt-5" },
      },
      hidden,
    );
    expect(Object.keys(result.breakdown)).toEqual(["codex"]);
    expect(result.hidden.tokens).toBe(50);
  });

  it("folds the legacy kilocode key into a hidden kilo client", () => {
    const result = filterSourceBreakdown({ kilocode: cell(30, 0) }, { clients: ["kilo"], models: [] });
    expect(result.breakdown).toEqual({});
  });

  it("never mutates the stored row", () => {
    const breakdown = { claude: { ...cell(50, 5), models: { opus: cell(40, 4), "local-x": cell(10, 1) } } };
    const snapshot = structuredClone(breakdown);
    filterSourceBreakdown(breakdown, hidden);
    expect(breakdown).toEqual(snapshot);
  });

  it("passes through a value that is not an object", () => {
    expect(filterSourceBreakdown(null, hidden)).toMatchObject({ breakdown: null, changed: false });
  });
});
