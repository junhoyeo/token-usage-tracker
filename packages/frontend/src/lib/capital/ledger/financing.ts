import type { AmountView, EventView } from "./model";
import type { CapitalEvent, EventType, Measure } from "./schema";

/** Financing is an economic category, independent of an event's canonical route. */
const FINANCING_TYPES: ReadonlySet<EventType> = new Set([
  "equity_round", "strategic_investment", "debt_facility", "tender_offer", "ipo", "public_offering", "registration", "form_d",
]);

const FINANCING_MEASURES: readonly Measure[] = [
  "equity_raised", "ipo_proceeds", "debt_raised", "form_d_amount_sold",
  "equity_investment", "investment_commitment", "secondary_sale", "form_d_offering_amount",
];

function isFinancing(event: CapitalEvent): boolean {
  return event.kind === "financing" || event.kind === "ipo" || event.kind === "filing" ||
    event.types.some((type) => FINANCING_TYPES.has(type)) ||
    event.amounts.some((amount) => FINANCING_MEASURES.includes(amount.measure));
}

/** The financing amount of an event, never a compute contract. It may be money that a later event counts. */
export function financingAmount(event: EventView): AmountView | null {
  // A current investment that a later round includes still comes before a conditional commitment
  // to invest more in the future.
  for (const measure of FINANCING_MEASURES) {
    for (const skipped of [null, "included_in"] as const) {
      const amount = event.amounts.find((a) => a.amount.measure === measure && a.skipped === skipped);
      if (amount) return amount;
    }
  }
  return null;
}

/** A participant's own financing, not a loan or investment it made in someone else. */
export function isCompanyFinancing(event: CapitalEvent, orgId: string): boolean {
  return isFinancing(event) && event.participants.some((p) =>
    p.org === orgId && p.roles.some((role) => role === "issuer" || role === "filer" || role === "borrower"),
  );
}
