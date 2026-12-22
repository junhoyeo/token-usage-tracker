import type { CSSProperties } from "react";
import type { FundingOrg } from "@/lib/capital/ledger/funding";
import styles from "./OrgTile.module.css";

/** A lab's glyph, else the company's own square picture, else its initials. The name is always next to it. */
export function OrgTile({ org, size }: { org: Pick<FundingOrg, "logo" | "avatar" | "monogram">; size: number }) {
  const src = org.logo ?? org.avatar;
  const side = org.logo ? Math.round(size * 0.62) : size;
  return (
    <span className={styles.tile} style={{ "--size": `${size}px` } as CSSProperties} aria-hidden="true">
      {/* eslint-disable-next-line @next/next/no-img-element -- small vendored marks */}
      {src ? <img src={src} alt="" width={side} height={side} loading="lazy" /> : org.monogram}
    </span>
  );
}
