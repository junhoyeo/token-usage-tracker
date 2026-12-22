/**
 * Capital URLs that no longer have a page, and where each one goes now. next.config.ts serves
 * them as redirects, so shared and indexed links do not end on a 404.
 *
 * A redirect runs before a page with the same path, so an organization that gets a page must leave
 * these lists. The capital tests check this.
 */
const CAPITAL = "/capital";

/** The lists of companies, investors, rounds, compute deals, spending and sectors are now one page. */
const REMOVED_PAGES = [
  "/capital/companies",
  "/capital/investors",
  "/capital/rounds",
  "/capital/compute",
  "/capital/spending",
  "/capital/sectors/:slug",
  // 13F holdings, which Tokscale no longer publishes.
  "/capital/portfolios",
  "/capital/funds/:path*",
  "/capital/investors/:slug/13f/:path*",
] as const;

/** Companies that also invest have one page, under companies. */
const MERGED_INVESTOR_SLUGS = [
  "alphabet",
  "amazon",
  "amd",
  "asml",
  "micron",
  "microsoft",
  "nvidia",
  "samsung-electronics",
] as const;

/** They only had 13F holdings. */
const REMOVED_INVESTOR_SLUGS = ["pershing-square", "thiel-macro"] as const;

const REMOVED_COMPANY_SLUGS = [
  "american-electric-power",
  "apple",
  "brookfield",
  "chipotle",
  "cms-energy",
  "dte-energy",
  "firstenergy",
  "hertz",
  "hilton",
  "howard-hughes",
  "mastercard",
  "netflix",
  "pershing-square-usa",
  "restaurant-brands-international",
  "seaport-entertainment",
  "sp-global",
  "tesla",
  "uber",
  "visa",
  "vista-energy",
] as const;

/** No round or deal in the ledger names them yet. They get a page once one does, so browsers must not keep the redirect. */
const WAITING_PAGES = [
  "/capital/companies/alibaba",
  "/capital/companies/constellation-energy",
  "/capital/companies/deepseek",
  "/capital/companies/meta",
  "/capital/companies/minimax",
  "/capital/companies/moonshot-ai",
  "/capital/companies/talen-energy",
  "/capital/companies/x-energy",
  "/capital/companies/zai",
  "/capital/investors/ark-venture-fund",
] as const;

export interface CapitalRedirect {
  source: string;
  destination: string;
  permanent: boolean;
}

const redirect = (source: string, destination: string): CapitalRedirect => ({ source, destination, permanent: true });

export const CAPITAL_REDIRECTS: readonly CapitalRedirect[] = [
  ...REMOVED_PAGES.map((source) => redirect(source, CAPITAL)),
  ...MERGED_INVESTOR_SLUGS.map((slug) => redirect(`/capital/investors/${slug}`, `/capital/companies/${slug}`)),
  ...REMOVED_INVESTOR_SLUGS.map((slug) => redirect(`/capital/investors/${slug}`, CAPITAL)),
  ...REMOVED_COMPANY_SLUGS.map((slug) => redirect(`/capital/companies/${slug}`, CAPITAL)),
  ...WAITING_PAGES.map((source) => ({ source, destination: CAPITAL, permanent: false })),
];
