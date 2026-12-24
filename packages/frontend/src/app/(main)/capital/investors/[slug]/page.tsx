import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { OrgPage, orgBySlug, orgMetadata, orgParams } from "../../_components/OrgPage";

interface PageProps {
  params: Promise<{ slug: string }>;
}

export const dynamicParams = false;

export const generateStaticParams = () => orgParams(false);

export async function generateMetadata({ params }: PageProps): Promise<Metadata> {
  return orgMetadata(orgBySlug((await params).slug, false));
}

export default async function InvestorPage({ params }: PageProps) {
  const org = orgBySlug((await params).slug, false);
  if (!org) notFound();
  return <OrgPage org={org} />;
}
