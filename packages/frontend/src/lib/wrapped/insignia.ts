import { Path2D, type SKRSContext2D } from "@napi-rs/canvas";
import type { Tier } from "./rarity";
import { tierPalette } from "./tierPalette";

export function capsuleStyle(tier: Tier, rank: number) {
  return { first: rank === 1, tint: tierPalette(tier).tint };
}

export function drawInsignia(
  g: SKRSContext2D, x: number, y: number, size: number,
  tier: Tier, rank: number, dark: boolean, accent: string,
) {
  const { first, tint } = capsuleStyle(tier, rank);
  const shade = first ? "#86522d" : accent;
  g.save();
  g.translate(x, y);
  g.scale(size / 64, size / 64);
  const ice = g.createLinearGradient(-22, -25, 14, 27);
  ice.addColorStop(0, dark ? "#ffffff" : shade);
  ice.addColorStop(0.47, tint);
  ice.addColorStop(1, dark ? accent : shade);
  g.fillStyle = ice;
  g.strokeStyle = dark ? accent : shade;
  g.lineWidth = 1.6;
  g.lineJoin = "round";

  function star(cx: number, cy: number, r: number, points: number) {
    g.beginPath();
    for (let i = 0; i < points * 2; i++) {
      const angle = i * Math.PI / points;
      const radius = i % 2 ? r * 0.39 : r;
      g.lineTo(cx + radius * Math.sin(angle), cy - radius * Math.cos(angle));
    }
    g.closePath();
    g.fill();
    g.stroke();
  }

  if (first) {
    g.beginPath();
    g.moveTo(-24, 14);
    g.lineTo(-30, -17);
    g.lineTo(-13, -4);
    g.lineTo(0, -25);
    g.lineTo(13, -4);
    g.lineTo(30, -17);
    g.lineTo(24, 14);
    g.closePath();
    g.fill();
    g.stroke();
    g.beginPath();
    g.roundRect(-24, 19, 48, 6, 3);
    g.fill();
    for (const dx of [-30, 0, 30]) {
      g.beginPath();
      g.arc(dx, dx ? -19 : -26, 3.6, 0, Math.PI * 2);
      g.fill();
    }
  } else if (tier === "Legendary") {
    // A two-handled gold cup, legible even on the Story thumbnail.
    const gold = g.createLinearGradient(-18, 0, 18, 0);
    gold.addColorStop(0, "#cf8534");
    gold.addColorStop(0.36, "#fff2bc");
    gold.addColorStop(0.68, "#ffcb70");
    gold.addColorStop(1, "#c4782c");
    g.lineWidth = 5;
    g.strokeStyle = dark ? "#ffdf96" : "#b97427";
    g.stroke(new Path2D("M-16 -17H-28Q-28 1 -12 4 M16 -17H28Q28 1 12 4"));
    const cup = new Path2D("M-19 -24H19Q19 5 4 10V17L14 21V25H-14V21L-4 17V10Q-19 5 -19 -24Z");
    g.fillStyle = gold;
    g.fill(cup);
    g.lineWidth = 1.6;
    g.strokeStyle = dark ? "#ffdfa4" : "#8f521f";
    g.stroke(cup);
    g.fillStyle = "#a55b19";
    g.fillRect(-15, -20, 30, 2.5);
  } else if (tier === "Rare" || tier === "Epic") {
    // Each facet shares vertices with its neighbours. Keep the facets
    // broad enough to survive downscaling and JPEG compression.
    const epic = tier === "Epic";
    const edge = epic ? "M0 -30L22 -13L19 13L0 30L-19 13L-22 -13Z"
      : "M-30 -8L-17 -23H17L30 -8L0 26Z";
    const outline = new Path2D(edge);
    g.fill(outline);
    function facet(path: string, color: string) {
      g.fillStyle = color;
      g.fill(new Path2D(path));
    }
    if (epic) {
      facet("M0 -30L-10 -9L-22 -13Z", "#f7eeff");
      facet("M0 -30L10 -9H-10Z", "#dbc8ff");
      facet("M0 -30L22 -13L10 -9Z", "#9e72eb");
      facet("M-22 -13L-10 -9L-9 10L-19 13Z", "#b792ff");
      facet("M10 -9L22 -13L19 13L9 10Z", "#7542c7");
      facet("M-10 -9H10L9 10H-9Z", "#9060ed");
      facet("M-10 -9H10L-9 10Z", "#cbadff");
      facet("M-19 13L-9 10L0 30Z", "#8051ce");
      facet("M-9 10H9L0 30Z", "#eacaff");
      facet("M9 10L19 13L0 30Z", "#b177f3");
    } else {
      facet("M-30 -8L-17 -23L-12 -8Z", "#85d8ff");
      facet("M-17 -23H0L-12 -8Z", "#efffff");
      facet("M0 -23L12 -8H-12Z", "#a2dfff");
      facet("M0 -23H17L12 -8Z", "#62b9ff");
      facet("M17 -23L30 -8H12Z", "#b1efff");
      facet("M-30 -8H-12L0 26Z", "#469ae5");
      facet("M-12 -8H12L0 26Z", "#92e3ff");
      facet("M-12 -8H0V26Z", "#d6f9ff");
      facet("M12 -8H30L0 26Z", "#2673cb");
    }
    g.strokeStyle = dark ? "#ffffffa6" : shade;
    g.stroke(outline);
  } else if (tier === "Uncommon") {
    star(-9, 5, 21, 4);
    star(15, -14, 12, 4);
  } else {
    star(0, 0, tier === "Common" ? 23 : 29, tier === "Common" ? 4 : 8);
  }
  g.restore();
}
