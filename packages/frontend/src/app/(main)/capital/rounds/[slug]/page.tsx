import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { EventPage, eventBySlug, eventMetadata, eventParams } from "../../_components/EventPage";

interface PageProps {
  params: Promise<{ slug: string }>;
}

export const dynamicParams = false;

export const generateStaticParams = () => eventParams("rounds");

export async function generateMetadata({ params }: PageProps): Promise<Metadata> {
  return eventMetadata(eventBySlug((await params).slug, "rounds"));
}

export default async function RoundPage({ params }: PageProps) {
  const e = eventBySlug((await params).slug, "rounds");
  if (!e) notFound();
  return <EventPage e={e} />;
}
