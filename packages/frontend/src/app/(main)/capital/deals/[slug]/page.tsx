import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { EventPage, eventBySlug, eventMetadata, eventParams } from "../../_components/EventPage";

interface PageProps {
  params: Promise<{ slug: string }>;
}

export const dynamicParams = false;

export const generateStaticParams = () => eventParams("deals");

export async function generateMetadata({ params }: PageProps): Promise<Metadata> {
  return eventMetadata(eventBySlug((await params).slug, "deals"));
}

export default async function DealPage({ params }: PageProps) {
  const e = eventBySlug((await params).slug, "deals");
  if (!e) notFound();
  return <EventPage e={e} />;
}
