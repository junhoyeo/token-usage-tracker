import { css } from "styled-components";

/**
 * Headline type: Cal Sans at its geometric setting. The font tightens its own spacing at large
 * sizes (optical size), so headlines take no letter-spacing. Digits keep their own widths; the
 * page shells ask for equal ones, which look loose at this size.
 */
export const displayType = css`
  font-weight: 600;
  font-variation-settings: var(--v2-display-settings);
  letter-spacing: 0;
  font-variant-numeric: normal;
`;
