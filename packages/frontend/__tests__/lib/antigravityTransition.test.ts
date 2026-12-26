import { describe, expect, it } from "vitest";
import { antigravityPriorCoverage } from "../../src/lib/db/antigravityStateCoverage";
import { planAntigravityTransition } from "../../src/lib/db/antigravityTransition";
import { SUPPORTED_VERSIONED_PARSERS } from "../../src/lib/db/parserHighWater";

const GEN = SUPPORTED_VERSIONED_PARSERS["antigravity-cli"];

function day(
  date: string,
  client: string,
  tokens: number,
  cost: number,
  costIsComplete?: boolean
) {
  return {
    date,
    clients: [
      {
        client,
        modelId: "gemini-3-pro",
        tokens: {
          input: tokens,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
        },
        cost,
        messages: 2,
      },
    ],
    ...(costIsComplete === undefined ? {} : { totals: { costIsComplete } }),
  };
}

function fullTrioVersions() {
  return Object.fromEntries(
    (["antigravity", "antigravity-cli", "antigravity-extension"] as const).map(
      (client) => [client, SUPPORTED_VERSIONED_PARSERS[client]]
    )
  );
}

function baseArgs(): Parameters<typeof planAntigravityTransition>[0] {
  return {
    submittedClients: new Set<string>(["antigravity-cli", "antigravity-extension"]),
    incomingVersions: fullTrioVersions(),
    persistedVersions: undefined,
    parserStates: undefined,
    fullHistory: true,
    isBackfill: false,
    contributions: [],
    existingDays: [],
  };
}

describe("planAntigravityTransition incomplete-pricing admission", () => {
  it("admits cost-incomplete usage when the full family declares supported generations", () => {
    const args = baseArgs();
    args.contributions = [
      // An unpriced Gemini model on a costIsComplete: false day. This is the
      // shape that used to freeze every later full-history submit.
      day("2026-09-20", "antigravity-cli", 1_000_000_000, 0, false),
      day("2026-09-21", "antigravity-extension", 2_100_000_000, 21, false),
    ];
    const plan = planAntigravityTransition(args);

    expect(plan.mode).toBe("replace");
    // All three pins, exactly the supported generations — the identity the
    // route persists.
    expect(plan.parserVersions).toEqual({
      antigravity: GEN,
      "antigravity-cli": GEN,
      "antigravity-extension": GEN,
    });
    expect(plan.layouts?.["antigravity-cli"]?.["2026-09-20"]).toBeDefined();
    expect(plan.layouts?.["antigravity-extension"]?.["2026-09-21"]).toBeDefined();
    // The absent desktop source starts empty rather than blocking the family.
    expect(plan.layouts?.["antigravity"]).toEqual({});
    expect(plan.warning).toContain("partial");
  });

  it("still freezes an unsupported incoming generation before any admission", () => {
    const args = baseArgs();
    args.contributions = [day("2026-09-20", "antigravity-cli", 100, 1, false)];
    const future = { ...args.incomingVersions, "antigravity-cli": GEN + 1 };
    const plan = planAntigravityTransition({ ...args, incomingVersions: future });
    expect(plan.mode).toBe("freeze");
    // Future declarations are pinned; tokens are not admitted.
    expect(plan.parserVersions).toEqual({ "antigravity-cli": GEN + 1 });
  });

  it("still freezes admission when a stored family generation is newer than supported", () => {
    const args = baseArgs();
    args.persistedVersions = { "antigravity-extension": GEN + 1 };
    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("freeze");
    expect(plan.parserVersions).toBeUndefined();
  });

  it("still freezes a member that omits its generation", () => {
    const args = baseArgs();
    const partial = { ...args.incomingVersions } as Record<string, number>;
    delete partial["antigravity"];
    const plan = planAntigravityTransition({ ...args, incomingVersions: partial });
    expect(plan.mode).toBe("freeze");
  });

  it("still freezes backfills, partial history, and coverage deficits", () => {
    const args = baseArgs();
    args.contributions = [day("2026-09-20", "antigravity-cli", 100, 1, false)];
    expect(
      planAntigravityTransition({ ...args, isBackfill: true }).mode
    ).toBe("freeze");
    expect(
      planAntigravityTransition({ ...args, fullHistory: false }).mode
    ).toBe("freeze");

    const credited = {
      ...args,
      existingDays: [
        {
          date: "2026-09-19",
          sourceBreakdown: {
            "antigravity-cli": {
              tokens: 5000,
              input: 5000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
              messages: 10,
              cost: 5,
              models: {},
            },
          },
        },
      ],
    };
    // The incomplete snapshot does not cover the credited lifetime.
    expect(planAntigravityTransition(credited).mode).toBe("freeze");
  });

  it("keeps complete pricing on the exact-replacement path", () => {
    const args = baseArgs();
    args.contributions = [
      day("2026-09-20", "antigravity-cli", 100, 1),
      day("2026-09-21", "antigravity-extension", 200, 2),
    ];
    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("replace");
    expect(plan.warning).not.toContain("partial");
  });

  it("replaces when historical gemini-default, unknown, or thinking model IDs are re-attributed to concrete models", () => {
    const args = baseArgs();
    args.existingDays = [
      {
        date: "2026-07-18",
        sourceBreakdown: {
          "antigravity-cli": {
            tokens: 69_226_019,
            input: 60_000_000,
            output: 1_000_000,
            cacheRead: 8_000_000,
            cacheWrite: 0,
            reasoning: 226_019,
            messages: 500,
            cost: 12,
            models: {
              "gemini-default": {
                tokens: 69_226_019,
                input: 60_000_000,
                output: 1_000_000,
                cacheRead: 8_000_000,
                cacheWrite: 0,
                reasoning: 226_019,
                messages: 500,
                cost: 12,
              },
            },
          },
        },
      },
      {
        date: "2026-08-27",
        sourceBreakdown: {
          "antigravity-cli": {
            tokens: 10_000,
            input: 8_000,
            output: 2_000,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 4,
            cost: 0.1,
            models: {
              unknown: {
                tokens: 3_000,
                input: 3_000,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 2,
                cost: 0,
              },
              "claude-opus-4-6-thinking": {
                tokens: 7_000,
                input: 5_000,
                output: 2_000,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 2,
                cost: 0.1,
              },
            },
          },
        },
      },
    ];
    args.contributions = [
      {
        date: "2026-07-18",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-extra-low",
            tokens: {
              input: 25_000_000,
              output: 400_000,
              cacheRead: 4_856_468,
              cacheWrite: 0,
              reasoning: 100_000,
            },
            cost: 5,
            messages: 220,
          },
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-medium",
            tokens: {
              input: 35_000_000,
              output: 600_000,
              cacheRead: 3_143_532,
              cacheWrite: 0,
              reasoning: 126_019,
            },
            cost: 7,
            messages: 280,
          },
        ],
      },
      {
        date: "2026-08-27",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.7-flash",
            tokens: {
              input: 3_000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0.01,
            messages: 2,
          },
          {
            client: "antigravity-cli",
            modelId: "claude-opus-4-6",
            tokens: {
              input: 5_000,
              output: 2_000,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0.1,
            messages: 2,
          },
        ],
      },
      {
        date: "2026-10-18",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-4-argon-trial",
            tokens: {
              input: 173_302,
              output: 1_857,
              cacheRead: 1_172_876,
              cacheWrite: 0,
              reasoning: 1_077,
            },
            cost: 0.4932,
            messages: 10,
          },
        ],
      },
    ];

    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("replace");
    expect(
      plan.layouts?.["antigravity-cli"]?.["2026-10-18"]?.models[
        "gemini-4-argon-trial"
      ]?.tokens
    ).toBe(1_349_112);
  });

  it("rebuilds schema v1 parserStates from credited existingDays instead of freezing on uncredited cellwise-max inflation", () => {
    const args = baseArgs();
    const creditedCell = {
      tokens: 100_000,
      input: 100_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 5,
      cost: 1,
      models: {
        "gemini-default": {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          cost: 1,
        },
      },
    };
    args.existingDays = [
      {
        date: "2026-08-07",
        sourceBreakdown: { "antigravity-cli": creditedCell },
      },
    ];
    // Schema v1 (stateVersion omitted) retained the old session-start day in
    // `days` alongside the re-dated day (`advanceDays`), inflating its sum to
    // 200,000 even though only 100,000 was ever credited in `existingDays`.
    args.parserStates = {
      "antigravity-cli": {
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          inputIncludingCacheRead: 100_000,
        },
        days: {
          "2026-08-07": creditedCell,
          "2026-08-08": creditedCell,
        },
      },
    };
    args.contributions = [
      {
        date: "2026-08-08",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-medium",
            tokens: {
              input: 120_000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 1.2,
            messages: 6,
          },
        ],
      },
    ];

    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("replace");
  });

  it("deduplicates legacy ledgers across surfaces even when a model ID was canonicalized between them", () => {
    const args = baseArgs();
    const makeCell = (modelId: string) => ({
      tokens: 100_000,
      input: 100_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 5,
      cost: 1,
      models: {
        [modelId]: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          cost: 1,
        },
      },
    });
    args.existingDays = [
      {
        date: "2026-08-07",
        sourceBreakdown: {
          "antigravity-cli": makeCell("claude-opus-4-6"),
        },
      },
    ];
    args.parserStates = {
      antigravity: {
        stateVersion: 2,
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          inputIncludingCacheRead: 100_000,
        },
        days: { "2026-08-07": makeCell("claude-opus-4-6-thinking") },
        observedDays: { "2026-08-07": makeCell("claude-opus-4-6-thinking") },
      },
      "antigravity-cli": {
        stateVersion: 2,
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          inputIncludingCacheRead: 100_000,
        },
        days: { "2026-08-07": makeCell("claude-opus-4-6") },
        observedDays: { "2026-08-07": makeCell("claude-opus-4-6") },
      },
    };
    args.contributions = [
      {
        date: "2026-08-07",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "claude-opus-4-6",
            tokens: {
              input: 100_000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 1,
            messages: 5,
          },
        ],
      },
    ];

    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("replace");
  });

  it("keeps distinct canonical models across legacy ledgers separate even when their seven-field totals match", () => {
    const args = baseArgs();
    const makeCell = (modelId: string) => ({
      tokens: 100_000,
      input: 100_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 5,
      cost: 1,
      models: {
        [modelId]: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          cost: 1,
        },
      },
    });
    args.existingDays = [
      {
        date: "2026-08-07",
        sourceBreakdown: {
          "antigravity-cli": makeCell("gemini-3-pro"),
        },
      },
    ];
    args.parserStates = {
      antigravity: {
        stateVersion: 2,
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          inputIncludingCacheRead: 100_000,
        },
        days: { "2026-08-07": makeCell("claude-sonnet-4-6") },
        observedDays: { "2026-08-07": makeCell("claude-sonnet-4-6") },
      },
      "antigravity-cli": {
        stateVersion: 2,
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 5,
          inputIncludingCacheRead: 100_000,
        },
        days: { "2026-08-07": makeCell("gemini-3-pro") },
        observedDays: { "2026-08-07": makeCell("gemini-3-pro") },
      },
    };
    args.contributions = [
      {
        date: "2026-08-07",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3-pro",
            tokens: {
              input: 150_000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 1.5,
            messages: 7,
          },
        ],
      },
    ];

    // 100,000 (claude-sonnet-4-6) + 100,000 (gemini-3-pro) = 200,000 distinct
    // credited tokens; a 150,000 snapshot does not cover the lifetime and freezes.
    expect(planAntigravityTransition(args).mode).toBe("freeze");
  });

  it("does not collapse two tier models within the same ledger when their seven-field vectors match", () => {
    const args = baseArgs();
    const tierModel = {
      tokens: 50_000,
      input: 50_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 3,
      cost: 0.5,
    };
    const twoTierCell = {
      tokens: 100_000,
      input: 100_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 6,
      cost: 1,
      models: {
        "gemini-3.5-flash-extra-low": tierModel,
        "gemini-3.5-flash-medium": tierModel,
      },
    };
    args.parserStates = {
      "antigravity-cli": {
        stateVersion: 2,
        version: 1,
        baselineEstablished: true,
        aggregate: {
          tokens: 100_000,
          input: 100_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 6,
          inputIncludingCacheRead: 100_000,
        },
        days: { "2026-08-07": twoTierCell },
        observedDays: { "2026-08-07": twoTierCell },
      },
    };
    args.contributions = [
      {
        date: "2026-08-07",
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-medium",
            tokens: {
              input: 60_000,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0.6,
            messages: 6,
          },
        ],
      },
    ];

    // Both 50,000 tier models belong to the same ledger (total 100,000), so a
    // 60,000 snapshot is below the credited total and must freeze.
    expect(planAntigravityTransition(args).mode).toBe("freeze");
  });
});

describe("antigravityPriorCoverage flash tier canonicalization", () => {
  const cell = (modelId: string) => ({
    tokens: 100_000,
    input: 100_000,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    reasoning: 0,
    messages: 5,
    cost: 1,
    models: {
      [modelId]: {
        tokens: 100_000,
        input: 100_000,
        output: 0,
        cacheRead: 0,
        cacheWrite: 0,
        reasoning: 0,
        messages: 5,
        cost: 1,
      },
    },
  });
  const ledger = (modelId: string) => ({
    stateVersion: 2,
    version: 1,
    baselineEstablished: true,
    aggregate: {
      tokens: 100_000,
      input: 100_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 5,
      inputIncludingCacheRead: 100_000,
    },
    days: { "2026-08-07": cell(modelId) },
    observedDays: { "2026-08-07": cell(modelId) },
  });

  it.each([
    "gemini-3.5-flash-extra-low",
    "gemini-3.5-flash-low",
    "gemini-3.5-flash-medium",
    "gemini-3.5-flash-high",
  ])("folds the resolved %s tier with its legacy gemini-default cell across surfaces", (tier) => {
    const prior = antigravityPriorCoverage([], {
      antigravity: ledger("gemini-default"),
      "antigravity-cli": ledger(tier),
    });
    expect(prior.unverifiable).toBe(false);
    expect(prior.total.tokens).toBe(100_000);
  });

  it("keeps a non-tier gemini-3.5-flash variant apart from a flash tier", () => {
    const prior = antigravityPriorCoverage([], {
      antigravity: ledger("gemini-3.5-flash-high"),
      "antigravity-cli": ledger("gemini-3.5-flash-lite"),
    });
    expect(prior.unverifiable).toBe(false);
    expect(prior.total.tokens).toBe(200_000);
  });
});

describe("planAntigravityTransition generation boundary", () => {
  const FAMILY = ["antigravity", "antigravity-cli", "antigravity-extension"] as const;
  const PREVIOUS = GEN - 1;
  const pins = (generation: number) =>
    Object.fromEntries(FAMILY.map((client) => [client, generation]));
  const DATE = "2026-08-10";
  const MODEL = "gemini-3.5-flash-high";
  // One response as the previous generation counted it (model enum added to
  // input, output and reasoning swapped) and as the registered one counts it.
  const previousCount = {
    tokens: { input: 1632, output: 40, cacheRead: 16000, cacheWrite: 0, reasoning: 300 },
    cost: 1.5,
    messages: 1,
  };
  const correctedCount = {
    tokens: { input: 500, output: 300, cacheRead: 16000, cacheWrite: 0, reasoning: 40 },
    cost: 1.2,
    messages: 1,
  };
  type Count = typeof previousCount;
  const snapshot = (count: Count) => [
    {
      date: DATE,
      clients: [{ client: "antigravity-cli", modelId: MODEL, ...count }],
      totals: { costIsComplete: true },
    },
  ];
  const stored = (count: Count, modelId: string = MODEL) => {
    const cell = {
      ...count.tokens,
      tokens: Object.values(count.tokens).reduce((sum, n) => sum + n, 0),
      messages: count.messages,
      cost: count.cost,
    };
    return [
      {
        date: DATE,
        sourceBreakdown: { "antigravity-cli": { ...cell, models: { [modelId]: cell } } },
      },
    ];
  };
  const proof = {
    "antigravity-cli": {
      [DATE]: { [MODEL]: { previous: previousCount, corrected: correctedCount } },
    },
  };

  describe("same-generation CLI transcript.jsonl fallback", () => {
    const count = (output: number, reasoning: number): Count => ({
      tokens: { input: 100, output, cacheRead: 0, cacheWrite: 0, reasoning },
      cost: 1,
      messages: 1,
    });
    const split = count(20, 10);
    const folded = count(30, 0);
    const missingToken = count(29, 0);

    it("preserves a covered date shift when the overlapping day appears to change split", () => {
      const plan = planAntigravityTransition({
        ...baseArgs(),
        submittedClients: new Set(FAMILY),
        persistedVersions: fullTrioVersions(),
        existingDays: [
          { ...stored(split)[0], date: "2026-08-09" },
          ...stored(folded),
        ],
        contributions: [
          ...snapshot(split),
          { ...snapshot(folded)[0], date: "2026-08-11" },
        ],
      });
      expect(plan.mode).toBe("replace");
    });

    it("freezes when the folded output belongs to a different model", () => {
      const plan = planAntigravityTransition({
        ...baseArgs(),
        submittedClients: new Set(FAMILY),
        persistedVersions: fullTrioVersions(),
        existingDays: stored(split, "another-model"),
        contributions: snapshot(folded),
      });
      expect(plan.mode).toBe("freeze");
    });

    it.each([
      ["unchanged split", split, split, false, "replace"],
      ["unchanged split with new extension usage", split, split, true, "replace"],
      ["conserved total with reasoning folded into output", split, folded, false, "replace"],
      ["conserved total with folded reasoning and new extension usage", split, folded, true, "replace"],
      ["conserved total with the split restored", folded, split, false, "replace"],
      ["actual loss of one CLI token", split, missingToken, false, "freeze"],
      ["actual loss of one CLI token despite 105 new extension tokens", split, missingToken, true, "freeze"],
    ] as const)("%s", (_, before, after, addExtension, mode) => {
      const contributions = snapshot(after);
      if (addExtension) {
        contributions[0].clients.push({
          client: "antigravity-extension",
          modelId: MODEL,
          ...count(5, 0),
        });
      }

      const plan = planAntigravityTransition({
        ...baseArgs(),
        submittedClients: new Set(FAMILY),
        persistedVersions: fullTrioVersions(),
        existingDays: stored(before),
        contributions,
      });

      expect(plan.mode).toBe(mode);
      if (mode === "freeze") {
        expect(plan.warning).toContain("does not cover this device's credited Antigravity family usage");
      }
    });
  });

  it("keeps accepting the previous generation from a device that has not moved on", () => {
    // Every CLI released before the registered generation declares the
    // previous one, and the receiver deploys before the next CLI ships.
    for (const persistedVersions of [undefined, pins(PREVIOUS)]) {
      const plan = planAntigravityTransition({
        ...baseArgs(),
        incomingVersions: pins(PREVIOUS),
        persistedVersions,
        contributions: snapshot(previousCount),
        existingDays: stored(previousCount),
      });
      expect(plan.mode).toBe("replace");
      expect(plan.parserVersions).toEqual(pins(PREVIOUS));
    }
  });

  it("moves the device to the registered generation when its proof corrects the stored cells", () => {
    const plan = planAntigravityTransition({
      ...baseArgs(),
      persistedVersions: pins(PREVIOUS),
      recountProofs: proof,
      contributions: snapshot(correctedCount),
      existingDays: stored(previousCount),
    });
    expect(plan.mode).toBe("replace");
    expect(plan.parserVersions).toEqual(pins(GEN));
    expect(plan.recountCostReduction).toBeCloseTo(0.3, 8);
  });

  const planWithCosts = (snapshotCost: number, proofCost: number) =>
    planAntigravityTransition({
      ...baseArgs(),
      persistedVersions: pins(PREVIOUS),
      recountProofs: {
        "antigravity-cli": {
          [DATE]: {
            [MODEL]: {
              previous: previousCount,
              corrected: { ...correctedCount, cost: proofCost },
            },
          },
        },
      },
      contributions: snapshot({ ...correctedCount, cost: snapshotCost }),
      existingDays: stored(previousCount),
    });

  it.each([
    ["is already at the stored scale", 1.2, 1.2],
    ["rounds down", 0.12572375, 0.12572375],
    ["rounds up", 0.12567375, 0.12567375],
    // The same prices summed in another order can land on either side of a
    // rounding boundary.
    ["straddles a rounding boundary", 0.12565000000000004, 0.12564999999999998],
  ])("accepts a proof whose cost %s in the folded snapshot", (_name, snapshotCost, proofCost) => {
    expect(planWithCosts(snapshotCost, proofCost).mode).toBe("replace");
  });

  it("still refuses a proof priced below the snapshot by more than rounding", () => {
    expect(planWithCosts(0.126, 0.1257).mode).toBe("freeze");
  });

  it("uses a DB-only day proof beside newly discovered transcript usage", () => {
    const transcriptDate = "2026-08-11";
    const transcript = day(transcriptDate, "antigravity-cli", 30, 0.1);
    transcript.clients[0].tokens.cacheWrite = 10;
    const args = {
      ...baseArgs(),
      persistedVersions: pins(PREVIOUS),
      recountProofs: proof,
      contributions: [...snapshot(correctedCount), transcript],
      existingDays: stored(previousCount),
    };
    const plan = planAntigravityTransition(args);
    expect(plan.mode).toBe("replace");
    expect(plan.parserVersions).toEqual(pins(GEN));
    expect(plan.layouts?.["antigravity-cli"]?.[transcriptDate]).toMatchObject({
      tokens: 40,
      cacheWrite: 10,
    });
    expect(plan.recountCostReduction).toBeUndefined();

    // Identical lifetime totals stored on another day are not evidence for
    // a partial recount. The original credit must still be covered.
    const differentDate = stored(previousCount).map((row) => ({ ...row, date: "2026-08-09" }));
    expect(planAntigravityTransition({ ...args, existingDays: differentDate }).mode).toBe("freeze");
    // A day with new fallback usage cannot stand in as a DB-only proof.
    expect(planAntigravityTransition({
      ...args,
      contributions: [...snapshot(correctedCount), { ...transcript, date: DATE }],
    }).mode).toBe("freeze");
  });

  it("does not spend credit from a re-attributed model in a partial proof", () => {
    const oldModel = "gemini-default";
    const zero = { tokens: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 }, cost: 0, messages: 0 };
    const old = stored(previousCount, oldModel);
    const movesModel = {
      "antigravity-cli": {
        [DATE]: {
          [oldModel]: { previous: previousCount, corrected: zero },
          [MODEL]: { previous: zero, corrected: correctedCount },
        },
      },
    };
    const args = {
      ...baseArgs(),
      persistedVersions: pins(PREVIOUS),
      existingDays: old,
      recountProofs: movesModel,
    };
    expect(planAntigravityTransition({ ...args, contributions: snapshot(correctedCount) }).mode).toBe("replace");
    expect(planAntigravityTransition({
      ...args,
      contributions: [...snapshot(correctedCount), day("2026-08-11", "antigravity-cli", 30, 0.1)],
    }).mode).toBe("freeze");
  });

  it("leaves the device on the previous generation when a registered snapshot freezes", () => {
    // Without a proof the corrected snapshot does not cover the stored cells.
    // They stay in the previous generation's units, so the marker must too:
    // a later proof can still correct them.
    const plan = planAntigravityTransition({
      ...baseArgs(),
      contributions: snapshot(correctedCount),
      existingDays: stored(previousCount),
    });
    expect(plan.mode).toBe("freeze");
    expect(plan.parserVersions).toEqual(pins(PREVIOUS));
  });

  it("still corrects a device whose only marker is one member an earlier receiver pinned", () => {
    // Before generation 2 was registered, a submit declaring it for one
    // member froze as a future generation and pinned only that member. No
    // cell changed, so the stored layout is still the previous generation's
    // and the proof must still apply.
    const plan = planAntigravityTransition({
      ...baseArgs(),
      persistedVersions: { "antigravity-extension": GEN },
      recountProofs: proof,
      contributions: snapshot(correctedCount),
      existingDays: stored(previousCount),
    });
    expect(plan.mode).toBe("replace");
    expect(plan.parserVersions).toEqual(pins(GEN));
    expect(plan.recountCostReduction).toBeCloseTo(0.3, 8);
  });

  it("ignores a recount proof once the device is on the registered generation", () => {
    // The stored cell equals the proof's previous side and the proof passes
    // every structural check. After the transition the stored cells are in
    // the registered generation's units, so equal counts prove nothing.
    const plan = planAntigravityTransition({
      ...baseArgs(),
      persistedVersions: pins(GEN),
      recountProofs: proof,
      contributions: snapshot(correctedCount),
      existingDays: stored(previousCount),
    });
    expect(plan.mode).toBe("freeze");
    expect(plan.recountCostReduction).toBeUndefined();
    expect(plan.parserVersions).toEqual(pins(GEN));
  });

  it("ignores a recount proof sent with the previous generation", () => {
    const plan = planAntigravityTransition({
      ...baseArgs(),
      incomingVersions: pins(PREVIOUS),
      recountProofs: proof,
      contributions: snapshot(correctedCount),
      existingDays: stored(previousCount),
    });
    expect(plan.mode).toBe("freeze");
    expect(plan.parserVersions).toEqual(pins(PREVIOUS));
  });

  it("freezes the previous generation once the device is on the registered one", () => {
    // An older CLI on the same device counts the same history higher. Letting
    // it replace the layout would undo the correction.
    const plan = planAntigravityTransition({
      ...baseArgs(),
      incomingVersions: pins(PREVIOUS),
      persistedVersions: pins(GEN),
      contributions: snapshot(previousCount),
      existingDays: stored(correctedCount),
    });
    expect(plan.mode).toBe("freeze");
    expect(plan.parserVersions).toEqual(pins(GEN));
    expect(plan.warning).toContain("Update the Tokscale CLI");
  });

  it("freezes a family that declares two generations at once", () => {
    const plan = planAntigravityTransition({
      ...baseArgs(),
      incomingVersions: { ...pins(GEN), antigravity: PREVIOUS },
      contributions: snapshot(correctedCount),
    });
    expect(plan.mode).toBe("freeze");
    expect(plan.parserVersions).toEqual(pins(PREVIOUS));
  });
});
