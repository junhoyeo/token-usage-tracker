import type { SKRSContext2D } from "@napi-rs/canvas";
import type { Tier } from "./rarity";
import { tierPalette } from "./tierPalette";
import { WRAPPED_RANGE } from "./stats";

// Rank positive days against each other so a single huge day can't wash
// out the year. Equal counts get the same level. Zero stays unlit.
export function activityLevels(counts: number[]) {
  const active = counts.filter(n => n > 0).sort((a, b) => a - b);
  const levels = new Map<number, number>();
  active.forEach((n, i) => levels.set(n, Math.ceil(5 * (i + 1) / active.length)));
  return counts.map(n => levels.get(n) ?? 0);
}

export function drawActivity(
  g: SKRSContext2D, counts: number[],
  { x, y, width, height, axisY, dark, tier, label }: {
    x: number; y: number; width: number; height: number; axisY: number;
    dark: boolean; tier?: Tier; label: string;
  },
) {
  const start = new Date(WRAPPED_RANGE.start);
  const offset = start.getUTCDay();
  const week = width / Math.ceil((counts.length + offset) / 7);
  const rowHeight = height / 7;
  const palette = tierPalette(tier);
  const ramp = dark ? ["#d7e0ff27", ...palette.dark] : ["#2037642b", ...palette.light];
  const peak = counts.indexOf(Math.max(...counts));
  const levels = activityLevels(counts);
  levels.forEach((level, i) => {
    const px = x + (Math.floor((i + offset) / 7) + 0.5) * week;
    const py = y + ((i + offset) % 7 + 0.5) * rowHeight;
    // Vary size gently so even consecutive peak days stay separated.
    const scale = 0.69 + 0.028 * level;
    const w = week * scale;
    const h = rowHeight * scale;
    g.beginPath();
    if (level === 0) {
      g.arc(px, py, week * 0.21, 0, Math.PI * 2);
    } else if (i === peak) {
      for (let j = 0; j < 8; j++) {
        const angle = j * Math.PI / 4;
        const r = j % 2 ? 0.26 : 0.54;
        g.lineTo(px + week * r * Math.cos(angle), py + rowHeight * r * Math.sin(angle));
      }
    } else {
      g.roundRect(px - w / 2, py - h / 2, w, h, w * 0.25);
    }
    g.fillStyle = i === peak && level ? (dark ? "#ffffff" : "#131735") : ramp[level];
    g.fill();
  });

  g.fillStyle = label;
  g.textAlign = "left";
  for (const [month, name] of ["JAN", "APR", "JUL", "OCT"].entries()) {
    const first = (Date.UTC(start.getUTCFullYear(), month * 3, 1) - start.getTime()) / 86400000;
    const col = Math.floor((first + offset) / 7);
    g.fillText(name, x + col * week, axisY);
  }
  if (counts[peak] > 0) {
    const date = new Date(start.getTime() + peak * 86400000);
    const day = date.toLocaleDateString("en-US", { timeZone: "UTC", month: "short", day: "numeric" });
    g.textAlign = "right";
    g.fillStyle = dark ? "#fff" : "#131735";
    g.fillText(`PEAK ${day.toUpperCase()}`, x + width, axisY, 9 * week);
  }
}
