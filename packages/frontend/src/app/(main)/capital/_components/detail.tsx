import Link from "next/link";
import type { CSSProperties, ReactNode } from "react";
import { LogoMosaic } from "@/components/mosaic/LogoMosaic";
import { InstantTooltip } from "@/components/ui/InstantTooltip";
import { capitalPath } from "@/lib/capital";
import { sourceShortLabel, type Source } from "@/lib/capital/ledger";
import type { FundingMark } from "@/lib/capital/ledger/funding";
import styles from "./detail.module.css";

/** The top of a detail page. With `money`, the mark next to it is drawn with that money. */
export function DetailHead({ money, children }: { money: FundingMark | null; children: ReactNode }) {
  return (
    <>
      <Link className={styles.back} href={capitalPath()}>
        <span aria-hidden="true">←</span> Capital
      </Link>
      <header className={styles.head}>
        <div>{children}</div>
        {money ? (
          <figure className={styles.mark} style={{ "--side": Math.max(money.mark.columns, money.mark.rows) } as CSSProperties}>
            <LogoMosaic mosaic={money.mark} />
            <figcaption>Each square is {money.cell}.</figcaption>
          </figure>
        ) : null}
      </header>
    </>
  );
}

export interface Stat {
  label: string;
  value: string;
  note?: ReactNode;
}

export function Stats({ items }: { items: Stat[] }) {
  if (items.length === 0) return null;
  return (
    <dl className={styles.stats}>
      {items.map(({ label, value, note }) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd>{value}</dd>
          {note ? <dd>{note}</dd> : null}
        </div>
      ))}
    </dl>
  );
}

/** Link to a source by its SEC form ("8-K") or its publisher. The full title is in the tooltip. */
export function SourceLink({ source }: { source: Source }) {
  return (
    <InstantTooltip as="a" className={styles.source} href={source.url} target="_blank" rel="noopener noreferrer" content={source.title}>
      {sourceShortLabel(source)} <span aria-hidden="true">↗</span>
    </InstantTooltip>
  );
}
