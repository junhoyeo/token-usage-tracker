// Hand-lettered Slopie signature. Share the same pen strokes between
// the accessible page credit and the high-resolution canvas export.
export const signature = {
  width: 236,
  height: 102,
  strokeWidth: 4.3,
  strokes: [
    "M54 34 C77 19 78 4 47 12 C17 21 7 39 27 44 C44 48 67 52 49 65 C28 81 -3 76 8 62 C13 56 24 55 35 56",
    "M44 69 C77 50 105 0 91 10 C76 20 54 81 75 66 Q82 62 91 51",
    "M103 49 C99 38 75 62 88 67 C97 72 111 51 102 49 C98 47 98 62 123 46",
    "M124 44 C119 56 107 80 101 93 C110 76 133 37 141 45 C149 53 126 73 121 63 C120 60 151 69 163 42",
    "M163 42 C149 67 155 70 176 51",
    "M172 26 l3 -4",
    "M172 56 C186 56 201 39 189 40 C176 40 160 72 192 59 Q205 54 218 41",
  ].join(" "),
  // Heavier downstrokes and a tapered underline.
  flourishes: [
    "M52 10 C14 26 17 38 27 44 C3 40 16 19 52 10",
    "M40 48 C92 54 39 77 18 75 C46 71 67 57 40 48",
    "M93 9 C74 27 65 65 70 68 Q47 66 93 9",
    "M99 45 C87 55 84 65 94 67 Q72 66 99 45",
    "M123 44 Q117 68 101 92 Z",
    "M164 41 Q151 66 161 63 Q146 65 164 41",
    "M187 40 Q169 63 185 61 Q161 64 187 40",
    "M52 84 Q130 62 232 70 Q136 70 52 85",
  ].join(" "),
} as const;
