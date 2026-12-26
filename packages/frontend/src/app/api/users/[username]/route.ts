import { getPublicProfileResponse } from "@/lib/publicProfileData";

// The response depends on the owner's latest visibility choices.
export const dynamic = "force-dynamic";

interface RouteParams {
  params: Promise<{ username: string }>;
}

export async function GET(request: Request, context: RouteParams) {
  return getPublicProfileResponse(request, context);
}
