import type { ClientBreakdownData, ModelBreakdownData } from "./helpers";
import {
  modelsForHighWater,
  PARSER_HIGH_WATER_STATE_VERSION,
  PROOF_COST_TOLERANCE as SNAPSHOT_COST_TOLERANCE,
  type ClientRecountProof,
  type DeviceParserStates,
  type RecountProofCell,
  type RecountProofEntry,
} from "./parserHighWater";
import { createSafeRecord, ownValue } from "../safeRecord";

export const ANTIGRAVITY_FAMILY = [
  "antigravity",
  "antigravity-cli",
  "antigravity-extension",
] as const;

export type AntigravityClient = (typeof ANTIGRAVITY_FAMILY)[number];
interface ValidatedAntigravityRecount {
  days: ClientRecountProof;
  coversSubmittedLayout: boolean;
}

export type AntigravityRecountProofs = Partial<
  Record<AntigravityClient, ValidatedAntigravityRecount>
>;

const PROOF_COST_TOLERANCE = 1e-6;

const COVERAGE_FIELDS = [
  "tokens",
  "input",
  "output",
  "cacheRead",
  "cacheWrite",
  "reasoning",
  "messages",
] as const;

type Coverage = Record<(typeof COVERAGE_FIELDS)[number], number>;
type PriorDay = { date?: string; sourceBreakdown: unknown };

function emptyCoverage(): Coverage {
  return {
    tokens: 0,
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    reasoning: 0,
    messages: 0,
  };
}

function addCoverage(target: Coverage, source: Partial<Coverage>): void {
  for (const field of COVERAGE_FIELDS) target[field] += source[field] ?? 0;
}

function coverage(cells: Array<ClientBreakdownData | undefined>): Coverage {
  const total = emptyCoverage();
  for (const cell of cells) {
    if (cell) addCoverage(total, cell);
  }
  return total;
}

function maximum(left: Coverage, right: Coverage): Coverage {
  const total = emptyCoverage();
  for (const field of COVERAGE_FIELDS) {
    total[field] = Math.max(left[field], right[field]);
  }
  return total;
}

function sameCoverage(left: Coverage, right: Coverage): boolean {
  return COVERAGE_FIELDS.every((field) => left[field] === right[field]);
}

function validProofUsage(usage: RecountProofCell | undefined): usage is RecountProofCell {
  if (!usage || !usage.tokens) return false;
  const { input, output, cacheRead, cacheWrite, reasoning } = usage.tokens;
  return (
    [input, output, cacheRead, cacheWrite, reasoning, usage.messages].every(
      (n) => Number.isSafeInteger(n) && n >= 0,
    ) &&
    Number.isFinite(usage.cost) &&
    usage.cost >= 0
  );
}

function usageToCoverage(usage: RecountProofCell): Coverage {
  const { input, output, cacheRead, cacheWrite, reasoning } = usage.tokens;
  return {
    tokens: input + output + cacheRead + cacheWrite + reasoning,
    input,
    output,
    cacheRead,
    cacheWrite,
    reasoning,
    messages: usage.messages,
  };
}

function modelToCoverage(model: ModelBreakdownData): Coverage {
  const reasoning = model.reasoning ?? 0;
  return {
    tokens:
      model.tokens ??
      model.input + model.output + model.cacheRead + model.cacheWrite + reasoning,
    input: model.input,
    output: model.output,
    cacheRead: model.cacheRead,
    cacheWrite: model.cacheWrite,
    reasoning,
    messages: model.messages,
  };
}

function validAntigravityDayInvariants(
  client: AntigravityClient,
  prev: Coverage,
  corr: Coverage,
): boolean {
  if (client === "antigravity-cli" || client === "antigravity-extension") {
    // v1 -> v2 for SQLite gen_metadata:
    // - #1 (model enum) was added to #2 (input_tokens) in v1, so v1 input >= v2 input
    //   and 0-token failed turns carrying only #1 were counted as messages in v1.
    // - #9 (thinking) and #10 (response output) were swapped in v1, and #3
    //   (total output) is used as a fallback when #9 == 0 && #10 == 0.
    // - #4 (cache_write_tokens) was 0 in v1.
    // - #5 (cache_read_tokens) is unchanged.
    return (
      prev.input >= corr.input &&
      prev.output + prev.reasoning <= corr.output + corr.reasoning &&
      prev.cacheRead === corr.cacheRead &&
      prev.cacheWrite === 0 &&
      prev.messages >= corr.messages
    );
  }
  // v1 -> v2 for desktop RPC JSONL cache:
  // - v1 output was outputTokens (responseOutputTokens + thinkingOutputTokens).
  // - v1 cacheWrite was hardcoded to 0.
  // - v1 dropped usage rows whose raw timestamp was null/0 instead of falling
  //   back to session_meta / file mtime.
  return (
    prev.input <= corr.input &&
    prev.cacheRead <= corr.cacheRead &&
    prev.cacheWrite === 0 &&
    prev.reasoning <= corr.reasoning &&
    prev.output <= corr.output + corr.reasoning &&
    prev.messages <= corr.messages
  );
}

/**
 * Validate a client's recount proof against the incoming folded snapshot and
 * the Antigravity v1 -> v2 structural invariants.
 */
export function validateAntigravityRecountProof(
  client: AntigravityClient,
  proof: ClientRecountProof | undefined,
  layoutDays: Record<string, ClientBreakdownData>,
): ValidatedAntigravityRecount | undefined {
  if (!proof || Object.keys(proof).length === 0) return undefined;
  const coversSubmittedLayout = Object.keys(layoutDays).every((date) => ownValue(proof, date) !== undefined);
  // The SQLite lanes may now include transcript-only usage. The old parser
  // never saw those days' full layout; only the date/model proofs supplied
  // for independently reconstructed database days can be used.
  if (!coversSubmittedLayout && client === "antigravity") return undefined;
  const days = createSafeRecord<Record<string, RecountProofEntry>>();
  for (const date of Object.keys(proof)) {
    const proofModels = ownValue(proof, date) ?? {};
    const submittedModels = modelsForHighWater(ownValue(layoutDays, date));
    const modelIds = new Set([
      ...Object.keys(proofModels),
      ...Object.keys(submittedModels),
    ]);
    const dayPrev = emptyCoverage();
    const dayCorr = emptyCoverage();
    let modelAttributionChanged = false;

    for (const modelId of modelIds) {
      const entry = ownValue(proofModels, modelId);
      const model = ownValue(submittedModels, modelId);
      if (
        !entry ||
        !validProofUsage(entry.previous) ||
        !validProofUsage(entry.corrected)
      ) {
        return undefined;
      }
      const prev = usageToCoverage(entry.previous);
      const corr = usageToCoverage(entry.corrected);
      addCoverage(dayPrev, prev);
      addCoverage(dayCorr, corr);
      // An older model ID disappearing or a new ID appearing can be ordinary
      // re-attribution. A partial proof must not subtract from the old ID
      // without carrying its unchanged usage to the new one.
      if (!coversSubmittedLayout && (
        sameCoverage(prev, emptyCoverage()) ||
        sameCoverage(corr, emptyCoverage()) ||
        !validAntigravityDayInvariants(client, prev, corr)
      )) modelAttributionChanged = true;
      if (!model) {
        if (
          !sameCoverage(corr, emptyCoverage()) ||
          entry.corrected.cost !== 0
        ) {
          return undefined;
        }
        continue;
      }
      if (
        !sameCoverage(modelToCoverage(model), corr) ||
        !Number.isFinite(model.cost) ||
        model.cost < 0 ||
        // The folded snapshot rounds cost to the stored scale; the proof does not.
        model.cost - entry.corrected.cost > SNAPSHOT_COST_TOLERANCE
      ) {
        return undefined;
      }
    }

    if (!validAntigravityDayInvariants(client, dayPrev, dayCorr)) {
      return undefined;
    }
    if (!modelAttributionChanged) days[date] = proofModels;
  }
  return Object.keys(days).length > 0 ? { days, coversSubmittedLayout } : undefined;
}

function findMatchingProofEntry(
  proofModels: Record<string, RecountProofEntry>,
  modelId: string,
  modelCoverage: Coverage,
  allowModelReattribution: boolean,
): RecountProofEntry | undefined {
  const exact = ownValue(proofModels, modelId);
  if (exact && sameCoverage(modelCoverage, usageToCoverage(exact.previous))) {
    return exact;
  }
  if (!allowModelReattribution) return undefined;
  if (modelId === "__legacy_cell__") {
    const entries = Object.values(proofModels).filter((entry) =>
      sameCoverage(modelCoverage, usageToCoverage(entry.previous)),
    );
    return entries.length === 1 ? entries[0] : undefined;
  }
  const canonical = canonicalLedgerModelId(modelId);
  const candidates = Object.entries(proofModels).filter(
    ([id, entry]) =>
      canonicalLedgerModelId(id) === canonical &&
      sameCoverage(modelCoverage, usageToCoverage(entry.previous)),
  );
  return candidates.length === 1 ? candidates[0][1] : undefined;
}

function adjustCellWithRecountProof(
  cell: ClientBreakdownData | undefined,
  date: string | undefined,
  proof: ValidatedAntigravityRecount | undefined,
): {
  cell: ClientBreakdownData | undefined;
  removedDelta: Coverage;
  removedCost: number;
} {
  if (!cell || !date || !proof) {
    return { cell, removedDelta: emptyCoverage(), removedCost: 0 };
  }
  const proofModels = ownValue(proof.days, date);
  if (!proofModels) {
    return { cell, removedDelta: emptyCoverage(), removedCost: 0 };
  }
  const models = modelsForHighWater(cell);
  let changed = false;
  const adjustedModels: Record<string, ModelBreakdownData> = {};
  const nextTotal = emptyCoverage();
  const removedDelta = emptyCoverage();
  let removedCost = 0;

  for (const [modelId, model] of Object.entries(models)) {
    const modelCov = modelToCoverage(model);
    const entry = findMatchingProofEntry(proofModels, modelId, modelCov, proof.coversSubmittedLayout);
    if (entry) {
      const prevCov = usageToCoverage(entry.previous);
      const corrCov = usageToCoverage(entry.corrected);
      if (
        !sameCoverage(prevCov, corrCov) ||
        (proof.coversSubmittedLayout &&
          Math.abs(entry.previous.cost - entry.corrected.cost) > PROOF_COST_TOLERANCE)
      ) {
        changed = true;
      }
      for (const field of COVERAGE_FIELDS) {
        removedDelta[field] += prevCov[field] - corrCov[field];
      }
      if (proof.coversSubmittedLayout) {
        removedCost += Math.max(0, entry.previous.cost - entry.corrected.cost);
      }
      if (sameCoverage(corrCov, emptyCoverage()) && entry.corrected.cost === 0) {
        continue;
      }
      adjustedModels[modelId] = {
        ...model,
        ...corrCov,
        cost: proof.coversSubmittedLayout ? entry.corrected.cost : model.cost,
      };
      addCoverage(nextTotal, corrCov);
    } else {
      adjustedModels[modelId] = model;
      addCoverage(nextTotal, modelCov);
    }
  }

  if (!changed) {
    return { cell, removedDelta: emptyCoverage(), removedCost: 0 };
  }
  if (
    Object.keys(adjustedModels).length === 0 &&
    sameCoverage(nextTotal, emptyCoverage())
  ) {
    return { cell: undefined, removedDelta, removedCost };
  }
  return {
    cell: {
      ...cell,
      ...nextTotal,
      models: adjustedModels,
    },
    removedDelta,
    removedCost,
  };
}

function sumProofTotals(proof: ClientRecountProof): {
  previous: Coverage;
  corrected: Coverage;
  removedCost: number;
} {
  const previous = emptyCoverage();
  const corrected = emptyCoverage();
  let removedCost = 0;
  for (const models of Object.values(proof)) {
    for (const entry of Object.values(models)) {
      addCoverage(previous, usageToCoverage(entry.previous));
      addCoverage(corrected, usageToCoverage(entry.corrected));
      removedCost += Math.max(0, entry.previous.cost - entry.corrected.cost);
    }
  }
  return { previous, corrected, removedCost };
}

type LegacyLedger = {
  days: Record<string, ClientBreakdownData>;
  aggregate: Coverage;
};

/** Per-field lifetime of one ledger: its aggregate or its day cells, whichever is larger. */
function ledgerLifetime(ledger: LegacyLedger): Coverage {
  const lifetime = coverage(Object.values(ledger.days));
  for (const field of COVERAGE_FIELDS) {
    const aggregate = ledger.aggregate[field];
    if (Number.isSafeInteger(aggregate) && aggregate > lifetime[field]) {
      lifetime[field] = aggregate;
    }
  }
  return lifetime;
}

/** The `model_Router` tiers the CLI parser resolves `gemini-default` into. */
const GEMINI_FLASH_TIER_IDS = new Set([
  "gemini-3.5-flash-extra-low",
  "gemini-3.5-flash-low",
  "gemini-3.5-flash-medium",
  "gemini-3.5-flash-high",
]);

/**
 * Normalize legacy Antigravity model IDs to their canonical family key when
 * comparing pre-transition per-surface parser ledgers. This lets surfaces that
 * recorded the same response before and after model canonicalization
 * (`gemini-default` / the `gemini-3.5-flash` tiers, `claude-*-thinking` ->
 * `claude-*`) fold as one lifetime while keeping distinct models (e.g.
 * `gemini-3-pro` vs. `claude-sonnet-4-6`) separate even when their seven-field
 * totals match. Only the tier IDs the parser emits fold; any other
 * `gemini-3.5-flash-*` variant (e.g. a future `-lite`) is a distinct model.
 *
 * Re-attributions out of `unknown` and `model_placeholder_*` cannot be
 * canonicalized: the concrete model is not derivable from the legacy ID. Those
 * cells keep their recorded IDs and are summed across surfaces, so prior
 * coverage can overcount and a multi-surface device may still freeze. That
 * errs safe: an uncovered snapshot freezes and never drops credited usage.
 */
function canonicalLedgerModelId(modelId: string): string {
  const trimmed = modelId.trim().toLowerCase();
  if (
    trimmed === "gemini-default" ||
    trimmed === "gemini-3-flash-a" ||
    trimmed === "gemini-3-flash-preview" ||
    trimmed === "gemini-3.5-flash" ||
    GEMINI_FLASH_TIER_IDS.has(trimmed)
  ) {
    return "gemini-3.5-flash";
  }
  if (trimmed.startsWith("claude-") && trimmed.endsWith("-thinking")) {
    return trimmed.slice(0, -"-thinking".length);
  }
  return trimmed;
}

function ledgerModels(ledger: LegacyLedger): Set<string> {
  const models = new Set<string>();
  for (const cell of Object.values(ledger.days)) {
    for (const modelId of Object.keys(modelsForHighWater(cell))) {
      models.add(canonicalLedgerModelId(modelId));
    }
  }
  return models;
}

/**
 * Ledgers that record one credited lifetime from different surfaces. Parsers
 * can date the same conversation differently (session start vs. per
 * generation) and canonicalize model IDs across releases, so their day cells
 * need not match. Identical lifetime totals on every field, the same canonical
 * models and at least one shared date are treated as the same lifetime.
 * Distinct usage with coincidentally equal totals is kept apart by requiring
 * matching canonical models and a shared date.
 */
function oneLifetime(ledgers: LegacyLedger[]): boolean {
  if (ledgers.length < 2) return false;
  const lifetime = ledgerLifetime(ledgers[0]);
  const models = [...ledgerModels(ledgers[0])].sort().join("\u0000");
  const dateSets = ledgers.map((ledger) => new Set(Object.keys(ledger.days)));
  return ledgers.every((ledger, index) =>
    sameCoverage(ledgerLifetime(ledger), lifetime) &&
    [...ledgerModels(ledger)].sort().join("\u0000") === models &&
    dateSets.every((other, otherIndex) =>
      otherIndex === index || [...dateSets[index]].some((date) => other.has(date)),
    ),
  );
}

/**
 * Combine the legacy per-client parser ledgers of the family.
 *
 * Legacy ledgers can overlap or be disjoint. A device that submitted the same
 * response from two surfaces before the family existed holds it in both
 * ledgers, while separate sessions are distinct credited usage. Summing
 * freezes the overlap case forever; a per-field max silently drops the
 * disjoint case on replace. Neither is sound alone, so a ledger is only
 * collapsed into another on a strong overlap signature, and everything else
 * stays conservative (summed, so an uncovered snapshot freezes, never drops):
 *
 * - Whole ledgers recording one lifetime (see `oneLifetime`) fold by max.
 * - Otherwise an identical (date, canonical model) cell in more than one
 *   ledger is treated as one response credited twice and counts once. Every
 *   other cell is distinct usage and is summed. A ledger's aggregate excess
 *   beyond its own day cells cannot be attributed to a cell, so it is also
 *   summed.
 *
 * Both are strong heuristics, not proofs: distinct usage whose totals match
 * on all seven fields would be undercounted.
 */
function legacyLedgerCoverage(
  ledgers: LegacyLedger[],
): { total: Coverage; unverifiable: boolean } {
  if (oneLifetime(ledgers)) {
    let total = emptyCoverage();
    let unverifiable = false;
    for (const ledger of ledgers) {
      const single = legacyLedgerCoverage([ledger]);
      total = maximum(total, single.total);
      unverifiable ||= single.unverifiable;
    }
    return { total, unverifiable };
  }

  const cellsByDateModel = new Map<string, Coverage[]>();
  const total = emptyCoverage();
  let unverifiable = false;

  for (const ledger of ledgers) {
    const seenInEarlierLedgers = new Map(
      [...cellsByDateModel.entries()].map(([key, vectors]) => [key, [...vectors]]),
    );
    for (const [date, cell] of Object.entries(ledger.days)) {
      for (const [modelId, model] of Object.entries(modelsForHighWater(cell))) {
        const vector = emptyCoverage();
        addCoverage(vector, model);
        const canonicalModelId = canonicalLedgerModelId(modelId);
        const key = `${date}\u0000${canonicalModelId}`;
        const earlier = seenInEarlierLedgers.get(key) ?? [];
        const matchIndex = earlier.findIndex((existing) =>
          sameCoverage(existing, vector),
        );
        if (matchIndex !== -1) {
          earlier.splice(matchIndex, 1);
          continue;
        }
        const seen = cellsByDateModel.get(key) ?? [];
        seen.push(vector);
        cellsByDateModel.set(key, seen);
        addCoverage(total, vector);
      }
    }

    const daysTotal = coverage(Object.values(ledger.days));
    for (const field of COVERAGE_FIELDS) {
      const aggregate = ledger.aggregate[field];
      if (!Number.isSafeInteger(aggregate) || aggregate < 0) {
        unverifiable = true;
        continue;
      }
      total[field] += Math.max(0, aggregate - daysTotal[field]);
    }
  }
  return { total, unverifiable };
}

// transcript.jsonl can fold thinking into output, or SQLite can restore the
// split. Only transfer the exact offset witnessed in the same CLI day/model.
// Keep the remaining family coverage and legacy ledger floors intact.
function alignCliOutputSplit(
  stored: ClientBreakdownData,
  incoming: ClientBreakdownData | undefined,
): ClientBreakdownData {
  if (!incoming || !stored.models) return stored;
  const total = emptyCoverage();
  let outputDelta = 0;
  for (const [modelId, before] of Object.entries(stored.models)) {
    if (!before || !COVERAGE_FIELDS.every((field) =>
      Number.isSafeInteger(before[field]) && before[field] >= 0
    )) return stored;
    addCoverage(total, before);
    const after = ownValue(incoming.models, modelId);
    if (!after || before.output === after.output) continue;
    if (
      before.output + before.reasoning === after.output + after.reasoning &&
      sameCoverage({ ...before, output: after.output, reasoning: after.reasoning }, after)
    ) {
      outputDelta += after.output - before.output;
    }
  }
  if (!outputDelta || !sameCoverage(total, stored)) return stored;
  return {
    ...stored,
    output: stored.output + outputDelta,
    reasoning: stored.reasoning - outputDelta,
  };
}

/** Combine the stored family ledger and legacy per-client parser ledgers. */
export function antigravityPriorCoverage(
  existingDays: PriorDay[],
  parserStates?: DeviceParserStates,
  recountProofs?: AntigravityRecountProofs,
  sameGenerationCli?: Record<string, ClientBreakdownData>,
): { total: Coverage; unverifiable: boolean; recountCostReduction: number } {
  const existingBreakdowns = existingDays.map((day) =>
    (day.sourceBreakdown ?? {}) as Record<string, ClientBreakdownData>,
  );

  let recountCostReduction = 0;
  const adjustedBreakdowns: Array<Record<string, ClientBreakdownData>> =
    existingBreakdowns.map(() => ({}));

  for (const client of ANTIGRAVITY_FAMILY) {
    const proof = ownValue(recountProofs, client);
    const rawClientCells = existingBreakdowns.map((breakdown) =>
      ownValue(breakdown, client),
    );
    const rawClientCoverage = coverage(rawClientCells);
    const proofTotals = proof?.coversSubmittedLayout ? sumProofTotals(proof.days) : undefined;

    if (
      proofTotals &&
      !sameCoverage(rawClientCoverage, emptyCoverage()) &&
      sameCoverage(rawClientCoverage, proofTotals.previous)
    ) {
      // Whole-client stored coverage matches the proof's v1 previous total
      // across all 7 fields (even if turns were simultaneously re-dated or
      // re-attributed across models). Represent the client's adjusted stored
      // coverage directly as `proofTotals.corrected`.
      const rawClientStoredCost = rawClientCells.reduce(
        (sum, c) => sum + (c?.cost ?? 0),
        0,
      );
      const allowedCostReduction = Math.min(
        proofTotals.removedCost,
        rawClientStoredCost,
      );
      recountCostReduction += allowedCostReduction;
      const firstIdx = rawClientCells.findIndex((c) => c !== undefined);
      if (firstIdx !== -1) {
        const correctedModels: Record<string, ModelBreakdownData> = {};
        if (proof) {
          for (const dayModels of Object.values(proof.days)) {
            for (const [modelId, entry] of Object.entries(dayModels)) {
              const existing = correctedModels[modelId] ?? {
                input: 0,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                cost: 0,
              };
              existing.input += entry.corrected.tokens.input;
              existing.output += entry.corrected.tokens.output;
              existing.cacheRead += entry.corrected.tokens.cacheRead;
              existing.cacheWrite += entry.corrected.tokens.cacheWrite;
              existing.reasoning += entry.corrected.tokens.reasoning;
              existing.cost += entry.corrected.cost;
              correctedModels[modelId] = existing;
            }
          }
        }
        adjustedBreakdowns[firstIdx][client] = {
          ...rawClientCells[firstIdx]!,
          ...proofTotals.corrected,
          models:
            Object.keys(correctedModels).length > 0
              ? correctedModels
              : rawClientCells[firstIdx]!.models,
        };
      }
      continue;
    }

    existingDays.forEach((day, index) => {
      const rawCell = rawClientCells[index];
      if (!rawCell) return;
      if (client === "antigravity-cli" && sameGenerationCli && day.date) {
        adjustedBreakdowns[index][client] = alignCliOutputSplit(
          rawCell,
          ownValue(sameGenerationCli, day.date),
        );
        return;
      }
      const adjusted = adjustCellWithRecountProof(rawCell, day.date, proof);
      const allowedCellReduction = Math.min(adjusted.removedCost, rawCell.cost);
      recountCostReduction += allowedCellReduction;
      if (adjusted.cell) {
        adjustedBreakdowns[index][client] = adjusted.cell;
      }
    });
  }

  const stored = coverage(
    adjustedBreakdowns.flatMap((breakdown) =>
      ANTIGRAVITY_FAMILY.map((client) => ownValue(breakdown, client)),
    ),
  );
  const ledgers: LegacyLedger[] = [];
  let unverifiable = false;

  for (const client of ANTIGRAVITY_FAMILY) {
    const state = ownValue(parserStates, client);
    if (!state) continue;
    const proof = ownValue(recountProofs, client);
    const proofTotals = proof?.coversSubmittedLayout ? sumProofTotals(proof.days) : undefined;
    if (
      state.stateVersion != null &&
      state.stateVersion !== PARSER_HIGH_WATER_STATE_VERSION
    ) {
      unverifiable = true;
    }
    if (!state.days || !state.aggregate) {
      unverifiable = true;
      continue;
    }
    if (
      !COVERAGE_FIELDS.every(
        (field) =>
          Number.isSafeInteger(state.aggregate[field]) &&
          state.aggregate[field] >= 0,
      )
    ) {
      unverifiable = true;
      continue;
    }
    if (state.stateVersion == null) {
      // Schema v1 stored every observed cell maximum (`advanceDays`) and
      // advanced its aggregate even when no cell could accept that growth.
      // Rebuild its ledger from the rows that were actually credited in
      // `existingDays`, matching `planParserHighWaterSubmission`.
      const creditedCells = adjustedBreakdowns
        .map((breakdown) => ownValue(breakdown, client))
        .filter((cell): cell is ClientBreakdownData => cell !== undefined);
      const creditedDays: Record<string, ClientBreakdownData> = {};
      existingDays.forEach((day, index) => {
        const cell = ownValue(adjustedBreakdowns[index], client);
        if (cell) creditedDays[day.date ?? String(index)] = cell;
      });
      ledgers.push({
        days: creditedDays,
        aggregate: coverage(creditedCells),
      });
      continue;
    }

    const rawLedger: LegacyLedger = {
      days: state.days,
      aggregate: state.aggregate,
    };
    if (
      proof &&
      proofTotals &&
      sameCoverage(ledgerLifetime(rawLedger), proofTotals.previous)
    ) {
      const correctedDays: Record<string, ClientBreakdownData> = {};
      for (const [date, models] of Object.entries(proof.days)) {
        const modelMap: Record<string, ModelBreakdownData> = {};
        const dayTotal = emptyCoverage();
        let dayCost = 0;
        for (const [modelId, entry] of Object.entries(models)) {
          const corrCov = usageToCoverage(entry.corrected);
          if (sameCoverage(corrCov, emptyCoverage()) && entry.corrected.cost === 0) {
            continue;
          }
          modelMap[modelId] = {
            ...corrCov,
            cost: entry.corrected.cost,
          };
          addCoverage(dayTotal, corrCov);
          dayCost += entry.corrected.cost;
        }
        if (Object.keys(modelMap).length > 0) {
          correctedDays[date] = {
            ...dayTotal,
            cost: dayCost,
            models: modelMap,
          };
        }
      }
      ledgers.push({
        days: correctedDays,
        aggregate: proofTotals.corrected,
      });
      continue;
    }

    if (proof) {
      const adjustedDays: Record<string, ClientBreakdownData> = {};
      const totalRemoved = emptyCoverage();
      for (const [date, cell] of Object.entries(state.days)) {
        const adjusted = adjustCellWithRecountProof(cell, date, proof);
        for (const field of COVERAGE_FIELDS) {
          totalRemoved[field] += adjusted.removedDelta[field];
        }
        if (adjusted.cell) {
          adjustedDays[date] = adjusted.cell;
        }
      }
      const adjustedAggregate = emptyCoverage();
      for (const field of COVERAGE_FIELDS) {
        adjustedAggregate[field] = Math.max(
          0,
          state.aggregate[field] - totalRemoved[field],
        );
      }
      ledgers.push({ days: adjustedDays, aggregate: adjustedAggregate });
      continue;
    }

    ledgers.push(rawLedger);
  }

  const legacy = legacyLedgerCoverage(ledgers);
  return {
    total: maximum(stored, legacy.total),
    unverifiable: unverifiable || legacy.unverifiable,
    recountCostReduction,
  };
}
