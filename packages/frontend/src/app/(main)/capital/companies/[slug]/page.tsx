import type { Metadata } from "next";
import { notFound } from "next/navigation";
import { OrgPage, orgBySlug, orgMetadata, orgParams } from "../../_components/OrgPage";

interface PageProps {
  params: Promise<{ slug: string }>;
}

export const dynamicParams = false;

export const generateStaticParams = () => orgParams(true);

export async function generateMetadata({ params }: PageProps): Promise<Metadata> {
  return orgMetadata(orgBySlug((await params).slug, true));
}

export default async function CompanyPage({ params }: PageProps) {
  const org = orgBySlug((await params).slug, true);
  if (!org) notFound();
  return <OrgPage org={org} />;
}
