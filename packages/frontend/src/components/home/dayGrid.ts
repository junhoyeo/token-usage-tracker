import type { DailyTokens } from "@/lib/explore";
import { enumerateDates } from "@/lib/explore/window";
import { cellsPath } from "@/lib/mosaic/cells";

export const WEEKDAYS = 7;
/** The year is drawn in two halves: side by side on wide screens, stacked on phones. */
export const HALF_WEEKS = 27;
/** Steps of brightness for a day with usage. */
const STEPS = 6;

const MONTH = new Intl.DateTimeFormat("en-US", { month: "short", timeZone: "UTC" });

export interface Day {
  date: string;
  tokens: number;
}

export interface HalfYear {
  /** Weeks of the year before this half. */
  from: number;
  weeks: number;
  /** One path per level: no usage, then the steps from low to high. */
  levels: string[];
  months: Array<{ label: string; week: number }>;
}

export interface DayGrid {
  days: Day[];
  /** Weekday of the first day, 0 for Sunday. */
  offset: number;
  weeks: number;
  biggest: Day;
  halves: HalfYear[];
}

/** 0 without usage, else 1 to STEPS. The square root keeps small days apart next to a very big one. */
export function dayLevel(tokens: number, max: number): number {
  if (tokens <= 0 || max <= 0) return 0;
  return Math.min(STEPS, 1 + Math.floor(Math.sqrt(tokens / max) * STEPS));
}

/** A year of days as a calendar: one column per week, Sunday on top. */
export function dayGrid(daily: DailyTokens): DayGrid {
  const days = enumerateDates(daily.start, daily.end).map((date, i) => ({ date, tokens: daily.tokens[i] ?? 0 }));
  const offset = new Date(`${daily.start}T00:00:00Z`).getUTCDay();
  const biggest = days.reduce((top, day) => (day.tokens > top.tokens ? day : top), days[0]);
  const weeks = Math.ceil((days.length + offset) / WEEKDAYS);

  const halves: HalfYear[] = [];
  for (let from = 0; from < weeks; from += HALF_WEEKS) {
    const width = Math.min(HALF_WEEKS, weeks - from);
    const dayAt = (x: number, y: number): Day | undefined => days[(from + x) * WEEKDAYS + y - offset];
    const levels = Array.from({ length: STEPS + 1 }, (_, level) =>
      cellsPath(width, WEEKDAYS, (x, y) => {
        const day = dayAt(x, y);
        return day !== undefined && dayLevel(day.tokens, biggest.tokens) === level;
      }),
    );
    // A label sits over the week of the 1st, and needs about two weeks of room.
    const months = Array.from({ length: width - 1 }, (_, week) => {
      const first = Array.from({ length: WEEKDAYS }, (_, y) => dayAt(week, y)).find((day) => day?.date.endsWith("-01"));
      return first ? [{ label: MONTH.format(new Date(`${first.date}T00:00:00Z`)), week }] : [];
    }).flat();
    halves.push({ from, weeks: width, levels, months });
  }
  return { days, offset, weeks, biggest, halves };
}
