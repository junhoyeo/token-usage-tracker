"use client";

import styled from "styled-components";
import { trackEvent } from "@/lib/analytics/events";
import { TOKSCALE_INSTAGRAM_HANDLE, TOKSCALE_INSTAGRAM_URL } from "@/lib/community";
import { Container, focusRing, Lead, Section, SectionCopy, SectionTitle, TextLink } from "./primitives";

/** The @tokscaleai post on the home page, replaced by hand. */
export const INSTAGRAM_POST = {
  href: "https://www.instagram.com/p/DemjVOaElI9/",
  /** Vendored card image (public/assets/v2/instagram, see SOURCES.json there). The page shows its upper half. */
  image: "/assets/v2/instagram/DemjVOaElI9.webp",
  alt: "Open the post on Instagram: a steel trophy on a blue background",
  /** The post's first line. */
  caption: "You opened your laptop for one small fix. Now the sky outside is turning blue.",
};

export function InstagramSection() {
  return (
    <Section aria-labelledby="home-instagram-title">
      <Container>
        <Layout>
          <SectionCopy>
            <SectionTitle id="home-instagram-title">{INSTAGRAM_POST.caption}</SectionTitle>
            <Lead>From our Instagram, with cards on how people build with AI and on the money behind it.</Lead>
            <Follow
              href={TOKSCALE_INSTAGRAM_URL}
              target="_blank"
              rel="noopener noreferrer"
              onClick={() =>
                trackEvent("outbound_link_clicked", { target: "instagram", location: "home_instagram_follow" })
              }
            >
              Follow {TOKSCALE_INSTAGRAM_HANDLE} <span aria-hidden="true">↗</span>
            </Follow>
          </SectionCopy>
          <PostLink
            href={INSTAGRAM_POST.href}
            target="_blank"
            rel="noopener noreferrer"
            onClick={() => trackEvent("outbound_link_clicked", { target: "instagram", location: "home_instagram_post" })}
          >
            {/* eslint-disable-next-line @next/next/no-img-element -- small vendored card image */}
            <img src={INSTAGRAM_POST.image} alt={INSTAGRAM_POST.alt} width={540} height={720} loading="lazy" decoding="async" />
          </PostLink>
        </Layout>
      </Container>
    </Section>
  );
}

const Layout = styled.div`
  display: grid;
  grid-template-columns: minmax(0, 1fr) 400px;
  gap: 48px;
  align-items: center;

  @media (max-width: 960px) {
    grid-template-columns: minmax(0, 1fr);
    gap: 28px;
  }
`;

const Follow = styled(TextLink)`
  align-self: flex-start;
`;

const PostLink = styled.a`
  display: block;
  border-radius: 12px;
  ${focusRing}

  img {
    display: block;
    width: 100%;
    height: auto;
    aspect-ratio: 3 / 2;
    border-radius: 12px;
    object-fit: cover;
    object-position: top;
    outline: 1px solid var(--v2-rule);
    outline-offset: -1px;
  }

  &:hover img {
    outline-color: var(--v2-text-subtle);
  }
`;
