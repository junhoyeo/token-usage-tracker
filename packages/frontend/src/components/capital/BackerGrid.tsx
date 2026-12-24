import Link from "next/link";
import type { CSSProperties } from "react";
import type { BackerGrid as BackerGridData } from "@/lib/capital/ledger/funding";
import { OrgTile } from "./OrgTile";
import styles from "./BackerGrid.module.css";

/** Investors against the rounds they were in: a bright square led the round, a dim one joined it. */
export function BackerGrid({ grid: { companies, investors, others } }: { grid: BackerGridData }) {
  const columns = companies.flatMap(({ color, rounds }) =>
    rounds.map((round, i) => ({ ...round, color, first: i === 0 ? "" : undefined })),
  );
  return (
    <>
      <table
        className={styles.grid}
        style={{ "--rounds": columns.length, "--companies": companies.length } as CSSProperties}
      >
        <colgroup>
          <col />
          {columns.map(({ key, first }) => (
            <col key={key} data-first={first} />
          ))}
        </colgroup>
        <thead>
          {companies.length > 1 ? (
            <tr>
              <td />
              {companies.map(({ org, rounds }) => (
                <th key={org.id} scope="colgroup" colSpan={rounds.length} data-first="">
                  <OrgTile org={org} size={28} />
                  <span>{org.name}</span>
                </th>
              ))}
            </tr>
          ) : null}
          <tr>
            <td />
            {columns.map(({ key, href, label, first }) => (
              <th key={key} scope="col" data-first={first}>
                <Link href={href}>{label}</Link>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {investors.map(({ org, href, roles }) => (
            <tr key={org.id} data-row-link="">
              <th scope="row">
                <span>
                  <OrgTile org={org} size={24} />
                  <Link href={href} data-row-primary="">
                    {org.name}
                  </Link>
                </span>
              </th>
              {roles.map((role, i) => (
                <td
                  key={columns[i].key}
                  data-first={columns[i].first}
                  data-role={role ?? undefined}
                  style={{ "--color": columns[i].color } as CSSProperties}
                >
                  {role ? <span className={styles.srOnly}>{role === "led" ? "Led" : "Joined"}</span> : null}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
      {others.length > 0 ? (
        <p className={styles.others}>
          In one round:{" "}
          {others.map(({ id, name, href }, i) => (
            <span key={id}>
              {i > 0 ? ", " : null}
              <Link href={href}>{name}</Link>
            </span>
          ))}
          .
        </p>
      ) : null}
    </>
  );
}
