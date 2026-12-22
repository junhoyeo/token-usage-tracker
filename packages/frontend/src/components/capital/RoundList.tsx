import Link from "next/link";
import { LogoMosaic } from "@/components/mosaic/LogoMosaic";
import type { FundingRow } from "@/lib/capital/ledger/funding";
import { OrgTile } from "./OrgTile";
import styles from "./RoundList.module.css";

/**
 * Funding rounds with their size, valuation and investors, or on an investor's page its part in them.
 * Each row opens the round. `company={false}` is for the page of the company that raised them.
 */
export function RoundList({ rows, company = true }: { rows: FundingRow[]; company?: boolean }) {
  return (
    <div className={styles.list}>
      <div className={styles.header} aria-hidden="true">
        <span>{company ? "Company" : "Round"}</span>
        <span>Raised</span>
        <span>Valuation</span>
        <span>{rows.some(({ part }) => part) ? "Role" : "Investors"}</span>
      </div>
      <ol className={styles.rows}>
        {rows.map((row) => (
          <li className={styles.row} key={row.key} data-row-link="">
            <div className={styles.name}>
              {company ? <OrgTile org={row.org} size={40} /> : null}
              <span>
                <Link href={row.href} data-row-primary="">
                  {company ? row.org.name : (row.label ?? "Funding round")}
                </Link>
                <small>{company && row.label ? `${row.label}, ${row.when}` : row.when}</small>
              </span>
            </div>
            <div className={styles.amount}>
              <span className={styles.srOnly}>Raised </span>
              {row.amount}
            </div>
            <div className={styles.bar}>{row.bar ? <LogoMosaic mosaic={row.bar} /> : null}</div>
            <div className={styles.valuation}>
              {row.valuation ? (
                <>
                  <span className={styles.at}>at </span>
                  {row.valuation}
                  <span className={styles.srOnly}> valuation</span>
                </>
              ) : (
                <span className={styles.none} aria-hidden="true">
                  —
                </span>
              )}
            </div>
            <div className={styles.investors}>
              {row.part ? (
                <span>{row.part}</span>
              ) : row.investorCount > 0 ? (
                <>
                  <span aria-hidden="true">
                    {row.investors.map((org) => (
                      <OrgTile key={org.id} org={org} size={24} />
                    ))}
                  </span>
                  <span>
                    <span className={styles.srOnly}>Investors: </span>
                    {investorNames(row)}
                  </span>
                </>
              ) : (
                <span className={styles.none} aria-hidden="true">
                  —
                </span>
              )}
            </div>
          </li>
        ))}
      </ol>
    </div>
  );
}

/** "SoftBank Group, a16z and 11 more". */
function investorNames({ investors, investorCount }: FundingRow): string {
  const names = investors.map((org) => org.name);
  if (investorCount <= 3) return names.join(", ");
  return `${names.slice(0, 2).join(", ")} and ${investorCount - 2} more`;
}
