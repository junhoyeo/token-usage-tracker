import { wrappedPath } from "@/lib/wrapped/card";
import { loadWrapped } from "@/lib/wrapped/load";
import { renderCard } from "@/lib/wrapped/render";

export async function GET(request: Request, { params }: { params: Promise<{ username: string }> }) {
  const { username } = await params;
  const url = new URL(request.url);
  const format = url.searchParams.get("format") ?? "wide";
  const theme = url.searchParams.get("theme") ?? "dark";
  const preview = url.searchParams.get("preview") === "1";
  if ((format !== "wide" && format !== "story") || (theme !== "dark" && theme !== "light")) {
    return new Response(null, { status: 400 });
  }

  const result = await loadWrapped(username);
  if (result.kind === "redirect") {
    return new Response(null, {
      status: result.status,
      headers: { Location: `${wrappedPath(result.username)}/card${url.search}` },
    });
  }
  if (result.kind !== "data") return new Response(null, { status: 404 });

  const bytes = await renderCard(result.stats, format, theme, preview);
  return new Response(new Uint8Array(bytes), {
    headers: {
      "Content-Type": preview ? "image/webp" : "image/jpeg",
      // Always consult the tagged profile cache after a visibility change or deletion.
      "Cache-Control": "private, no-store",
    },
  });
}
