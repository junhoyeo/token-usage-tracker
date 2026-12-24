/**
 * Data for the Models section on the home page: the most used model of each lab, drawn as its mark
 * with one cell per person.
 */
import { markMosaic, type LogoMosaic } from "@/lib/mosaic/marks";
import { getModelLeaderboard, type Coverage, type ModelUsageRow } from "./index";

export interface HomeModel extends Pick<ModelUsageRow, "key" | "name" | "activeUsers" | "adoption"> {
  mark: LogoMosaic;
}

export interface HomeModels {
  models: HomeModel[];
  /** 1, until the biggest mark would need more than MAX_CELLS cells. */
  peoplePerCell: number;
  coverage: Coverage;
}

const LABS = 5;
const MAX_CELLS = 1500;

/** `rows` ranked by active users. Models without a known lab or mark are left out. */
export function buildHomeModels(rows: readonly ModelUsageRow[], coverage: Coverage): HomeModels | null {
  const byLab = new Map<string, ModelUsageRow>();
  for (const row of rows) {
    if (row.labSlug && row.logoUrl && !byLab.has(row.labSlug)) byLab.set(row.labSlug, row);
  }
  const top = [...byLab.values()].slice(0, LABS);
  if (top.length === 0) return null;
  const peoplePerCell = Math.ceil(top[0].activeUsers / MAX_CELLS);
  return {
    models: top.map(({ key, name, activeUsers, adoption, logoUrl }) => ({
      key,
      name,
      activeUsers,
      adoption,
      mark: markMosaic(logoUrl, Math.max(1, Math.round(activeUsers / peoplePerCell))),
    })),
    peoplePerCell,
    coverage,
  };
}

export async function getHomeModels(): Promise<HomeModels | null> {
  const { rows, coverage } = await getModelLeaderboard({ period: "30d", sort: "users", limit: 1000 });
  return buildHomeModels(rows, coverage);
}
