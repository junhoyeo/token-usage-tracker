import type { Metadata, Viewport } from "next";
import { connection } from "next/server";
import { JetBrains_Mono } from "next/font/google";
import NextTopLoader from "nextjs-toploader";
import { ToastContainer } from "react-toastify";
import { WebAnalytics } from "@/components/analytics/WebAnalytics";
import { isPrerenderedDeployment } from "@/lib/prerender";
import { Providers } from "@/lib/providers";
import { getRootMetadata } from "@/lib/seo/rootMetadata";
import { calSans, calSansExtended } from "./fonts";
import "./globals.css";
import "react-toastify/dist/ReactToastify.css";

const jetbrainsMono = JetBrains_Mono({
  variable: "--font-mono",
  subsets: ["latin"],
  display: "swap",
});

export async function generateMetadata(): Promise<Metadata> {
  // APP_URL belongs to the container runtime, not the Docker build. Make
  // metadata request-dynamic so self-hosted deployments emit their own origin.
  // Calling connection() here makes every route render per request, so skip it
  // where the origin is known at build time.
  if (!isPrerenderedDeployment()) await connection();
  return getRootMetadata();
}

export const viewport: Viewport = {
  width: "device-width",
  initialScale: 1,
};

export default function RootLayout({ children }: Readonly<{ children: React.ReactNode }>) {
  return (
    <html lang="en" className={`${calSans.variable} ${calSansExtended.variable} ${jetbrainsMono.variable}`}>
      <body>
        <NextTopLoader color="#3B82F6" showSpinner={false} />
        <Providers>
          {children}
        </Providers>
        <ToastContainer position="top-right" />
        {process.env.VERCEL ? <WebAnalytics /> : null}
      </body>
    </html>
  );
}
